// SPDX-License-Identifier: MIT
// Unordered access views of some of a volume's depth slices. check-volumes.py
// cuts the driver's code for the descriptor and the clear out of its sources
// and links the converted shaders. The volume here is memory.
#include "winemetal.h"
#include <algorithm>
#include <array>
#include <bit>
#include <cassert>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <d3d12.h>
#include <tuple>
#include <vector>
#if __has_include("pvg_depth_range.hpp")
#include "pvg_depth_range.hpp"
#endif

#define ERR(...) ((void)0)
#define WARN(...) ((void)0)

static unsigned failed, wrong;

// One level of a volume. Coordinates past its sides read 0 and write nothing.
struct Volume {
  uint32_t width, height, depth;
  std::vector<uint64_t> texel;
  uint64_t *at(uint32_t x, uint32_t y, uint32_t z) {
    return x < width && y < height && z < depth ? &texel[(size_t(z) * height + y) * width + x] : nullptr;
  }
};

static uint32_t thread[3];

// An atomic outside the volume's depth: what Metal does then is not written
// down, so none may come. Its sides are the program's own affair.
static uint64_t *atomic_at(Volume *v, uint32_t x, uint32_t y, uint32_t z) {
  wrong += z >= v->depth;
  return v->at(x, y, z);
}
extern "C" {
uint32_t mock_id(uint32_t i) { return thread[i]; }
uint32_t mock_size(Volume *v, uint32_t side) { return !v ? 0 : side == 0 ? v->width : side == 1 ? v->height : v->depth; }
uint32_t mock_read(Volume *v, uint32_t x, uint32_t y, uint32_t z) {
  auto *t = v->at(x, y, z);
  return t ? *t : 0;
}
void mock_write(Volume *v, uint32_t x, uint32_t y, uint32_t z, uint32_t c) {
  if (auto *t = v->at(x, y, z))
    *t = c;
}
uint32_t mock_add(Volume *v, uint32_t x, uint32_t y, uint32_t z, uint32_t c) {
  auto *t = atomic_at(v, x, y, z);
  uint32_t old = t ? *t : 0;
  if (t)
    *t = old + c;
  return old;
}
uint32_t mock_cas(Volume *v, uint32_t x, uint32_t y, uint32_t z, uint32_t want, uint32_t c) {
  auto *t = atomic_at(v, x, y, z);
  uint32_t old = t ? *t : 0;
  if (t && old == want)
    *t = c;
  return old;
}
void mock_max64(Volume *v, uint32_t x, uint32_t y, uint32_t z, uint64_t c) {
  if (auto *t = atomic_at(v, x, y, z))
    *t = std::max(*t, c);
}
uint64_t mock_read64(Volume *v, uint32_t x, uint32_t y, uint32_t z) {
  auto *t = atomic_at(v, x, y, z);
  return t ? *t : 0;
}
void mock_write64(Volume *v, uint32_t x, uint32_t y, uint32_t z, uint64_t c) {
  if (auto *t = atomic_at(v, x, y, z))
    *t = c;
}
using Shader = void(uint64_t **table);
Shader dxil_uav, dxil_uav64, dxil_lock64, dxil_offset, dxil_srv, dxbc_uav;
}

namespace WMT {
struct Device {};
using ComputePipelineState = const char *;
template <typename T> using Reference = T;
struct Size { uint32_t width, height, depth; };
} // namespace WMT

namespace dxmt {

// As much of DXMT as the cut code takes.
template <typename T> struct Rc {
  T *p = nullptr;
  Rc() = default;
  Rc(T *p) : p(p) {}
  T *ptr() const { return p; }
  T *operator->() const { return p; }
  explicit operator bool() const { return p; }
};
template <typename T> using SimpleCommandContext = T &;
using TextureViewKey = uint32_t;
using BufferViewKey = uint32_t;
struct FormatDesc { WMTPixelFormat PixelFormat; };
using MTL_DXGI_FORMAT_DESC = FormatDesc;
static HRESULT MTLQueryDXGIFormat(WMT::Device, DXGI_FORMAT, FormatDesc &f) { return f.PixelFormat = WMTPixelFormatR32Uint, S_OK; }
static WMTPixelFormat MTLGetUnsignedIntegerFormat(WMTPixelFormat f) { return f; }
template <typename T> static HRESULT ExtractEntireResourceViewDescription(const D3D12_RESOURCE_DESC &r, T *d) {
  *d = {.Format = r.Format, .ViewDimension = D3D12_UAV_DIMENSION_TEXTURE3D, .Texture3D = {0, 0, r.DepthOrArraySize}};
  return S_OK;
}
struct TextureViewDescriptor {
  WMTPixelFormat format;
  WMTTextureType type;
  unsigned firstMiplevel, miplevelCount, firstArraySlice, arraySize;
};
struct Texture {
  Volume levels[4];
  TextureViewKey fullView = 0;
  struct View { struct { uint64_t handle; } texture; uint64_t gpuResourceID; };
  TextureViewKey createView(const TextureViewDescriptor &d) { return d.firstMiplevel; }
  View made;
  View &view(TextureViewKey k) { return made = {{1}, (uint64_t)&levels[k]}; }
  TextureViewKey checkViewUseFormat(TextureViewKey k, WMTPixelFormat) { return k; }
  WMTTextureType textureType(TextureViewKey) { return WMTTextureType3D; }
  WMTPixelFormat pixelFormat(TextureViewKey) { return WMTPixelFormatR32Uint; }
  unsigned width(TextureViewKey k) { return levels[k].width; }
  unsigned height(TextureViewKey k) { return levels[k].height; }
  unsigned depth(TextureViewKey k) { return levels[k].depth; }
  unsigned depth() { return levels[0].depth; }
  unsigned arrayLength(TextureViewKey) { return 1; }
};
struct BufferView { WMTPixelFormat format; uint64_t suballocation_texel; };
struct Buffer {
  BufferView v{};
  BufferView viewDescriptor(BufferViewKey) { return v; }
  BufferView &view_(BufferViewKey) { return v; }
  BufferViewKey createView(BufferView) { return 0; }
  Buffer *current() { return this; }
  uint64_t currentSuballocationOffset(uint64_t = 0) { return 0; }
};
enum ResourceAccess { Write };

#include "metadata.inc"
enum class ShaderVisibleDescriptorType { Null, UAVTexture, UAVTexelBuffer, UAVBuffer };
struct CPUStorage {
  ShaderVisibleDescriptorType type;
  struct {
    Texture *texture;
    TextureViewKey view;
#if __has_include("pvg_depth_range.hpp")
    DepthRange range;
#endif
  } UAVTexture;
  struct { Buffer *buffer; BufferViewKey view; struct { uint32_t firstElement, elementCount; } slice; } UAVTexelBuffer;
  struct { Buffer *buffer; struct { uint32_t byteOffset, byteLength; } slice; } UAVBuffer;
};
struct GPUStorage { struct { uint64_t resource_id, metadata, padding[2]; } UAVTexture; };
struct Residency { uint64_t a, b, c; };
struct HeapBase { virtual ~HeapBase() = default; };
struct Heap : HeapBase {
  std::vector<CPUStorage> descriptors_ = std::vector<CPUStorage>(1);
  std::vector<Residency> residency_ = std::vector<Residency>(1);
  GPUStorage gpu[2]{}, *mapped_argument_buffer_ = gpu;
  void ResidencyChanged() {}
  CPUStorage &GetDescriptor(UINT i) { return descriptors_[i]; }
#include "heap.inc"
};
struct Device { WMT::Device GetMTLDevice() { return {}; } };
static std::pair<Heap *, UINT> GetShaderVisibleDescriptorHeap(Device *, D3D12_CPU_DESCRIPTOR_HANDLE h) { return {(Heap *)h.ptr, 0}; }

struct Resource {
  Device device, *device_ = &device;
  D3D12_RESOURCE_DESC desc_{};
  Texture storage;
  Rc<Texture> texture = &storage;
#include "view.inc"
};

// Metal's side of a clear: the kernels as they are, and the threads one by one.
namespace msl {
using uint = uint32_t;
struct uint2 { uint x, y; };
static uint2 operator+(uint2 a, uint2 b) { return {a.x + b.x, a.y + b.y}; }
struct uint3 {
  uint2 xy;
  uint z;
  uint3(uint x, uint y, uint z) : xy{x, y}, z(z) {}
};
struct alignas(16) float4 { float x, y, z, w; };
struct alignas(16) uint4 { uint x, y, z, w; };
namespace access { enum kind { write }; }
static uint32_t bits(float4 c) { return std::bit_cast<uint32_t>(c.x); }
static uint32_t bits(uint4 c) { return c.x; }
template <typename T, access::kind> struct texture3d {
  Volume *v;
  template <typename C> void write(C c, uint3 p) {
    auto *t = v->at(p.xy.x, p.xy.y, p.z);
    wrong += !t;
    if (t)
      *t = bits(c);
  }
};
#include "kernels.inc"
} // namespace msl

#include "clear.inc"

struct Allocator {
  const char *pso = nullptr;
  Volume *bound = nullptr;
  alignas(16) unsigned char bytes[64];
  size_t size = 0;
  const char *getComputePipeline(const char *name) { return name; }
  void startComputePass() {}
  void endPass() {}
  void setComputePSO(const char *p, WMT::Size) { pso = p; }
  template <typename T> void setComputeTexture(unsigned, T &&t, TextureViewKey k, int) { bound = &t->levels[k]; }
  template <typename... A> void setComputeTexelBuffer(A &&...) { abort(); }
  template <typename... A> void setComputeBuffer(A &&...) { abort(); }
  void *setComputeBytes(unsigned, size_t n) { assert(n <= sizeof(bytes)); return size = n, bytes; }
  void dispatch(WMT::Size n) {
    const bool f = !strcmp(pso, "cs_clear_texture3d_float");
    // Metal reads the whole structure, and takes no dispatch of nothing.
    wrong += !f && strcmp(pso, "cs_clear_texture3d_uint");
    wrong += size < sizeof(msl::DXMTClearFloatMetadata) || !n.width || !n.height || !n.depth;
    for (uint32_t z = 0; z < n.depth; z++)
      for (uint32_t y = 0; y < n.height; y++)
        for (uint32_t x = 0; x < n.width; x++)
          if (f)
            msl::cs_clear_texture3d_float({bound}, *(msl::DXMTClearFloatMetadata *)bytes, {x, y, z});
          else
            msl::cs_clear_texture3d_uint({bound}, *(msl::DXMTClearUintMetadata *)bytes, {x, y, z});
  }
  ClearUAV<Allocator> clear_uav_{{}, *this};
};
struct List {
  Device device, *device_ = &device;
  Allocator allocator, *allocator_ = &allocator;
  void EndCommandListPass() {}
#include "clear_list.inc"
};

static uint64_t value(uint32_t x, uint32_t y, uint32_t z) { return 1 + x + 10 * y + 100 * z; }

static void
fill(Resource &r, uint32_t w, uint32_t h, uint32_t d) {
  r.desc_.Format = DXGI_FORMAT_R32_UINT;
  r.desc_.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE3D;
  r.desc_.Width = w, r.desc_.Height = h, r.desc_.DepthOrArraySize = d;
  for (unsigned l = 0; l < 4; l++) {
    Volume v{std::max(1u, w >> l), std::max(1u, h >> l), std::max(1u, d >> l), {}};
    for (uint32_t z = 0; z < v.depth; z++)
      for (uint32_t y = 0; y < v.height; y++)
        for (uint32_t x = 0; x < v.width; x++)
          v.texel.push_back(value(x, y, z));
    r.storage.levels[l] = v;
  }
}

struct Range { uint32_t level, first, count; };

static void
view(Resource &r, Heap &heap, Range v, bool described = true) {
  D3D12_UNORDERED_ACCESS_VIEW_DESC d{};
  d.Format = DXGI_FORMAT_R32_UINT, d.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE3D;
  d.Texture3D.MipSlice = v.level, d.Texture3D.FirstWSlice = v.first, d.Texture3D.WSize = v.count;
  if (FAILED(r.CreateUnorderedAccessView(nullptr, described ? &d : nullptr, {(SIZE_T)&heap})))
    abort();
}

static void
result(const char *what, const char *how, bool ok) {
  ok = ok && !wrong;
  failed += !ok;
  printf("%s %s: %s\n", ok ? "ok  " : "FAIL", what, how);
  wrong = 0;
}

// Every place in the view and some outside it, each on a fresh volume.
static void
shader(const char *what, const char *how, Shader *run, Range v, uint32_t slices, bool described = true) {
  const bool wide = run == dxil_uav64, locked = run == dxil_lock64, offset = run == dxil_offset;
  bool ok = true;
  for (uint32_t z : {0u, 1u, slices - 1, slices, slices + 1, 11u, 12u, 0x7fffffffu, 0xfffffff8u, ~0u, 0u - v.first})
    for (uint32_t x : {0u, 2u, 9u}) {
      Resource r;
      Heap heap;
      fill(r, 8, 6, 12);
      view(r, heap, v, described);
      auto want = r.storage.levels[v.level];
      uint32_t out[8];
      memset(out, 0xcc, sizeof(out));
      heap.gpu[1].UAVTexture.resource_id = (uint64_t)out, heap.gpu[1].UAVTexture.metadata = sizeof(out);
      static uint32_t locks[4096];
      uint64_t *arguments[] = {(uint64_t *)heap.gpu, (uint64_t *)locks};
      thread[0] = x, thread[1] = 1, thread[2] = z;
      run(arguments);
      // Read, write 1000 more, add 7, and exchange that for 5.
      const uint32_t at = z + offset;
      auto *t = at < slices ? want.at(x, 1, v.first + at) : nullptr;
      uint32_t old = t ? *t : 0, stored = t ? old + 1000 : 0;
      if (wide && t)
        *t = std::max<uint64_t>(*t, 77);
      if (locked && t)
        *t += 77;
      if (locked || offset)
        ok &= out[0] == old;
      else if (!wide) {
        if (t)
          *t = 5;
        ok &= out[0] == old && out[1] == stored && out[2] == (t ? stored + 7 : 0);
      }
      ok &= out[4] == want.width && out[5] == want.height && out[6] == slices;
      ok &= want.texel == r.storage.levels[v.level].texel;
    }
  result(what, how, ok);
}

static void
clear(const char *what, const char *how, Range v, uint32_t slices, bool integer, const D3D12_RECT *rect) {
  Resource r;
  Heap heap;
  fill(r, 8, 6, 12);
  view(r, heap, v);
  auto want = r.storage.levels[v.level];
  const uint32_t u[4] = {4242, 1, 2, 3};
  const float f[4] = {0.75f, 1, 2, 3};
  for (uint32_t z = v.first; z < v.first + slices; z++)
    for (uint32_t y = rect ? rect->top : 0; y < (rect ? rect->bottom : want.height); y++)
      for (uint32_t x = rect ? rect->left : 0; x < (rect ? rect->right : want.width); x++)
        *want.at(x, y, z) = integer ? u[0] : std::bit_cast<uint32_t>(f[0]);
  List l;
  D3D12_CPU_DESCRIPTOR_HANDLE h{(SIZE_T)&heap};
  if (integer)
    l.ClearUnorderedAccessViewUint({}, h, nullptr, u, rect ? 1 : 0, rect);
  else
    l.ClearUnorderedAccessViewFloat({}, h, nullptr, f, rect ? 1 : 0, rect);
  result(what, how, want.texel == r.storage.levels[v.level].texel);
}

} // namespace dxmt

int
main() {
  using namespace dxmt;
  const struct { const char *name; Range v; uint32_t slices; } views[] = {
      {"the whole volume", {0, 0, 12}, 12},       {"the whole of level 1", {1, 0, ~0u}, 6},
      {"slices 0 to 3", {0, 0, 4}, 4},            {"slices 8 to 11", {0, 8, 4}, 4},
      {"slice 5 to the end", {0, 5, ~0u}, 7},     {"slice 2 of level 1", {1, 2, 1}, 1},
      {"more than there are", {0, 10, 8}, 2},     {"none, past the end", {1, 6, 1}, 0},
  };
  const struct { const char *name; Shader *run; } shaders[] = {
      {"DXIL", dxil_uav}, {"DXIL, 64-bit atomic", dxil_uav64}, {"DXIL, 64-bit atomic by lock", dxil_lock64},
      {"DXIL, a read with an offset", dxil_offset}, {"DXBC", dxbc_uav}};
  for (auto &s : shaders) {
    for (auto &v : views)
      shader(v.name, s.name, s.run, v.v, v.slices);
    shader("no description", s.name, s.run, {0, 0, 0}, 12, false);
  }
  {
    // The word behind a texture's address is a level of detail and a length here.
    Resource r;
    fill(r, 8, 6, 12);
    uint32_t out[8];
    uint64_t descriptors[2][4] = {{(uint64_t)&r.storage.levels[0], 1ull << 32 | std::bit_cast<uint32_t>(1.5f)}, {(uint64_t)out, sizeof(out)}};
    auto *table = descriptors[0];
    bool ok = true;
    for (uint32_t z : {0u, 11u, 12u}) {
      thread[0] = 3, thread[1] = 2, thread[2] = z;
      dxil_srv(&table);
      ok &= out[0] == (z < 12 ? value(3, 2, z) : 0) && out[6] == 12;
    }
    result("a shader resource view", "DXIL", ok);
  }
  const D3D12_RECT rect{1, 2, 3, 3};
  for (auto &v : views) {
    clear(v.name, "clear, floating point", v.v, v.slices, false, nullptr);
    clear(v.name, "clear, integer", v.v, v.slices, true, nullptr);
    clear(v.name, "clear of a rectangle", v.v, v.slices, true, &rect);
  }
  printf("volume_view_test: %s\n", failed ? "FAIL" : "PASS");
  return failed != 0;
}
