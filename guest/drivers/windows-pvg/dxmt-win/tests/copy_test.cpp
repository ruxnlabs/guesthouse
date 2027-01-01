// SPDX-License-Identifier: MIT
// CopyTextureRegion and CopyResource of the command list, against textures in
// memory. A blit fails the test where the Mac's side would refuse it, which ends
// the context there, and for depth and colour in one blit: the Mac's side lets
// that pass by its size, but Metal defines no such copy.
#include "dxmt_format.cpp"
#include "util_bit.hpp"
#include <algorithm>
#include <cstdio>
#include <cstring>
#include <d3d12.h>
#include <functional>
#include <map>
#include <memory>
#include <vector>

#undef WARN
#define WARN(...) ((void)0)
#define PVG_LENS(kind, detail) ((void)0)
#undef IMPLEMENT_ME
#define IMPLEMENT_ME abort();

WINEMETAL_API bool MTLDevice_supportsFamily(obj_handle_t, enum WMTGPUFamily) { return true; }

namespace dxmt {

UINT DecomposeSubresource(const D3D12_RESOURCE_DESC &Desc, UINT Subresource = 0, UINT *pMipSlice = NULL,
                          UINT *pArraySlice = NULL, UINT *pPlaneSlice = NULL);
#include "extents.inc"

static unsigned refused, blits, stagings;
static void
rule(bool ok, const char *what) {
  if (!ok) {
    refused++;
    printf("  refused: %s\n", what);
  }
}

// One plane of one level and slice.
struct Part {
  unsigned width, height, depth, texel;
  std::vector<uint8_t> bytes;
  uint8_t *at(unsigned x, unsigned y, unsigned z) { return &bytes[((size_t(z) * height + y) * width + x) * texel]; }
};

struct Texture {
  WMTPixelFormat format;
  WMTTextureType type;
  unsigned samples, block, levels, slices;
  std::map<unsigned, Part> parts; // plane, slice, level

  Texture *current() { return this; }
  obj_handle_t texture() { return (obj_handle_t)this; }
  WMTPixelFormat pixelFormat() { return format; }
  WMTTextureType textureType() { return type; }
  unsigned sampleCount() { return samples; }
  Part &part(unsigned level, unsigned slice, unsigned plane) {
    static Part none{};
    auto found = parts.find(plane << 24 | slice << 8 | level);
    rule(found != parts.end(), "a level, a slice or a plane that is not there");
    return found == parts.end() ? none : found->second;
  }
};

struct Memory {
  std::vector<uint8_t> bytes;
  Memory *current() { return this; }
  obj_handle_t buffer() { return (obj_handle_t)this; }
};

struct MTLD3D12Resource final : ID3D12Resource {
  D3D12_RESOURCE_DESC desc{};
  std::unique_ptr<Texture> texture;
  std::unique_ptr<Memory> buffer;

  HRESULT STDMETHODCALLTYPE QueryInterface(REFIID, void **) override { return E_NOINTERFACE; }
  ULONG STDMETHODCALLTYPE AddRef() override { return 1; }
  ULONG STDMETHODCALLTYPE Release() override { return 1; }
  HRESULT STDMETHODCALLTYPE GetPrivateData(REFGUID, UINT *, void *) override { return E_FAIL; }
  HRESULT STDMETHODCALLTYPE SetPrivateData(REFGUID, UINT, const void *) override { return E_FAIL; }
  HRESULT STDMETHODCALLTYPE SetPrivateDataInterface(REFGUID, const IUnknown *) override { return E_FAIL; }
  HRESULT STDMETHODCALLTYPE SetName(const WCHAR *) override { return S_OK; }
  HRESULT STDMETHODCALLTYPE GetDevice(REFIID, void **) override { return E_FAIL; }
  HRESULT STDMETHODCALLTYPE Map(UINT, const D3D12_RANGE *, void **) override { return E_FAIL; }
  void STDMETHODCALLTYPE Unmap(UINT, const D3D12_RANGE *) override {}
#ifdef WIDL_EXPLICIT_AGGREGATE_RETURNS
  D3D12_RESOURCE_DESC *STDMETHODCALLTYPE GetDesc(D3D12_RESOURCE_DESC *out) override { return *out = desc, out; }
  D3D12_RESOURCE_DESC GetDesc() { return desc; }
#else
  D3D12_RESOURCE_DESC STDMETHODCALLTYPE GetDesc() override { return desc; }
#endif
  D3D12_GPU_VIRTUAL_ADDRESS STDMETHODCALLTYPE GetGPUVirtualAddress() override { return 0; }
  HRESULT STDMETHODCALLTYPE WriteToSubresource(UINT, const D3D12_BOX *, const void *, UINT, UINT) override { return E_FAIL; }
  HRESULT STDMETHODCALLTYPE ReadFromSubresource(void *, UINT, UINT, UINT, const D3D12_BOX *) override { return E_FAIL; }
  HRESULT STDMETHODCALLTYPE GetHeapProperties(D3D12_HEAP_PROPERTIES *, D3D12_HEAP_FLAGS *) override { return E_FAIL; }
};

// The options name the plane; a depth or colour texture has only the one.
static unsigned
planeOf(Texture &t, unsigned options) {
  bool planar = DepthStencilPlanarFlags(t.format) == 3;
  rule(!planar || options == WMTBlitOptionDepthFromDepthStencil || options == WMTBlitOptionStencilFromDepthStencil,
       "both planes at once");
  rule(planar || !options, "an option for a texture with one plane");
  return options == WMTBlitOptionStencilFromDepthStencil;
}

static void
linear(Texture &t, Memory &m, unsigned level, unsigned slice, unsigned options, WMTOrigin o, WMTSize s, uint64_t offset,
       uint32_t row, uint32_t image, bool to_texture) {
  blits++;
  auto &p = t.part(level, slice, planeOf(t, options));
  rule(t.samples == 1, "a multisampled texture and a buffer");
  if (refused)
    return;
  unsigned b = t.block, w = (s.width + b - 1) / b, h = (s.height + b - 1) / b, x = o.x / b, y = o.y / b;
  rule(w && h && s.depth && x + w <= p.width && y + h <= p.height && o.z + s.depth <= p.depth, "a box past the level");
  rule(row % p.texel == 0 && offset % p.texel == 0 && row >= w * p.texel && (image || s.depth == 1), "the row's pitch");
  rule(offset + uint64_t(image) * (s.depth - 1) + uint64_t(row) * (h - 1) + w * p.texel <= m.bytes.size(),
       "past the buffer");
  if (refused)
    return;
  for (unsigned z = 0; z < s.depth; z++)
    for (unsigned r = 0; r < h; r++) {
      auto *linear = &m.bytes[offset + uint64_t(image) * z + uint64_t(row) * r], *texel = p.at(x, y + r, o.z + z);
      memcpy(to_texture ? texel : linear, to_texture ? linear : texel, w * p.texel);
    }
}

static void
direct(Texture &s, unsigned sl, unsigned ss, WMTOrigin so, WMTSize size, Texture &d, unsigned dl, unsigned ds, WMTOrigin o) {
  blits++;
  rule(s.samples == 1 && d.samples == 1, "a multisampled texture");
  rule(s.format == d.format || (!DepthStencilPlanarFlags(s.format) && !DepthStencilPlanarFlags(d.format)),
       "depth and colour, or two kinds of depth");
  rule(s.block == d.block, "blocks and texels");
  for (unsigned plane = 0; plane < (DepthStencilPlanarFlags(s.format) == 3 ? 2 : 1) && !refused; plane++) {
    auto &a = s.part(sl, ss, plane), &b = d.part(dl, ds, plane);
    rule(a.texel == b.texel, "texels of two sizes");
    unsigned k = s.block, w = (size.width + k - 1) / k, h = (size.height + k - 1) / k;
    rule(so.x / k + w <= a.width && so.y / k + h <= a.height && so.z + size.depth <= a.depth && o.x / k + w <= b.width &&
             o.y / k + h <= b.height && o.z + size.depth <= b.depth, "a box past the level");
    for (unsigned z = 0; z < size.depth && !refused; z++)
      for (unsigned y = 0; y < h; y++)
        memcpy(b.at(o.x / k, o.y / k + y, o.z + z), a.at(so.x / k, so.y / k + y, so.z + z), w * a.texel);
  }
}

struct Allocator {
  std::vector<std::shared_ptr<void>> kept;
  std::vector<std::function<void()>> commands;

  std::pair<WMT::Buffer, uint64_t> AllocateTempBuffer(size_t size, size_t align) {
    stagings++;
    auto m = std::make_shared<Memory>(Memory{std::vector<uint8_t>(size + align, 0xcd)});
    kept.push_back(m);
    return {WMT::Buffer{m->buffer()}, align};
  }
  template <typename T> T &EncodeBlitCommand() {
    auto c = std::make_shared<T>();
    kept.push_back(c);
    commands.push_back([c] { run(*c); });
    return *c;
  }
  static void run(wmtcmd_blit_copy_from_buffer_to_buffer &) { abort(); }
  static void run(wmtcmd_blit_copy_texture &c) {
    auto &s = *(Texture *)c.src, &d = *(Texture *)c.dst;
    rule(s.format == d.format, "whole textures of two formats");
    for (auto &[key, part] : s.parts)
      if (!refused)
        d.part(key & 255, key >> 8 & 0xffff, key >> 24).bytes = part.bytes;
    blits++;
  }
  static void run(wmtcmd_blit_copy_from_texture_to_texture &c) {
    direct(*(Texture *)c.src, c.src_level, c.src_slice, c.src_origin, c.src_size, *(Texture *)c.dst, c.dst_level,
           c.dst_slice, c.dst_origin);
  }
  static void run(wmtcmd_blit_copy_from_buffer_to_texture_withblitoption &c) {
    linear(*(Texture *)c.dst, *(Memory *)c.src, c.level, c.slice, c.options, c.origin, c.size, c.src_offset,
           c.bytes_per_row, c.bytes_per_image, true);
  }
  static void run(wmtcmd_blit_copy_from_texture_to_buffer_withblitoption &c) {
    linear(*(Texture *)c.src, *(Memory *)c.dst, c.level, c.slice, c.options, c.origin, c.size, c.offset,
           c.bytes_per_row, c.bytes_per_image, false);
  }
};

struct List {
  Allocator allocator, *allocator_ = &allocator;
  struct Device { WMT::Device GetMTLDevice() { return {}; } } device, *device_ = &device;
  bool PreBlit() { return true; }
#include "copies.inc"
};

static constexpr auto DEPTH = D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL;
static constexpr auto NONE = D3D12_RESOURCE_FLAG_NONE;

struct Shape { unsigned width = 37, height = 21, layers = 1, levels = 1, samples = 1; bool volume = false; };

// As d3d12_texture.cpp makes it. The contents are different in every byte.
static std::unique_ptr<MTLD3D12Resource>
make(DXGI_FORMAT format, D3D12_RESOURCE_FLAGS flags, Shape s, uint32_t seed) {
  auto r = std::make_unique<MTLD3D12Resource>();
  r->desc.Dimension = s.volume ? D3D12_RESOURCE_DIMENSION_TEXTURE3D : D3D12_RESOURCE_DIMENSION_TEXTURE2D;
  r->desc.Width = s.width, r->desc.Height = s.height, r->desc.DepthOrArraySize = s.layers;
  r->desc.MipLevels = s.levels, r->desc.Format = format, r->desc.SampleDesc.Count = s.samples, r->desc.Flags = flags;
  MTL_DXGI_FORMAT_DESC f;
  if (FAILED(MTLQueryDXGIFormat({}, format, f)))
    abort();
  auto pixel = f.PixelFormat;
  if (flags & DEPTH)
    pixel = pixel == WMTPixelFormatR32Uint ? WMTPixelFormatDepth32Float : pixel == WMTPixelFormatR16Uint ? WMTPixelFormatDepth16Unorm : pixel;
  unsigned block = f.Flag & MTL_DXGI_FORMAT_BC ? 4 : 1, slices = s.volume ? 1 : s.layers;
  r->texture.reset(new Texture{pixel, s.volume ? WMTTextureType3D : slices > 1 ? WMTTextureType2DArray : WMTTextureType2D,
                               s.samples, block, s.levels, slices});
  for (unsigned plane = 0; plane < f.PlanarCount; plane++)
    for (unsigned slice = 0; slice < slices; slice++)
      for (unsigned level = 0; level < s.levels; level++) {
        Part p{(std::max(1u, s.width >> level) + block - 1) / block, (std::max(1u, s.height >> level) + block - 1) / block,
               s.volume ? std::max(1u, s.layers >> level) : 1, f.PlanarCount > 1 ? plane ? 1 : 4 : f.BytesPerTexel};
        p.bytes.resize(size_t(p.width) * p.height * p.depth * p.texel);
        for (auto &b : p.bytes)
          b = (seed = seed * 1664525 + 1013904223) >> 24;
        r->texture->parts[plane << 24 | slice << 8 | level] = std::move(p);
      }
  return r;
}

static unsigned failed;

static void
result(const char *what, bool ok) {
  ok = ok && !refused;
  failed += !ok;
  printf("%s %s\n", ok ? "ok  " : "FAIL", what);
  refused = blits = stagings = 0;
}

static bool
same(Texture &a, Texture &b) {
  for (auto &[key, part] : a.parts)
    if (b.parts.at(key).bytes != part.bytes)
      return false;
  return true;
}

static void
whole(const char *what, DXGI_FORMAT sf, D3D12_RESOURCE_FLAGS sflags, DXGI_FORMAT df, D3D12_RESOURCE_FLAGS dflags,
      Shape shape = {}) {
  auto s = make(sf, sflags, shape, 1), d = make(df, dflags, shape, 2);
  List l;
  l.CopyResource(d.get(), s.get());
  for (auto &c : l.allocator.commands)
    c();
  // All parts go through one buffer.
  result(what, same(*s->texture, *d->texture) && stagings <= 1);
}

static void
nothing(const char *what, DXGI_FORMAT sf, Shape ss, DXGI_FORMAT df, Shape ds) {
  auto s = make(sf, DEPTH, ss, 1), d = make(df, NONE, ds, 2), before = make(df, NONE, ds, 2);
  List l;
  l.CopyResource(d.get(), s.get());
  for (auto &c : l.allocator.commands)
    c();
  result(what, !blits && same(*before->texture, *d->texture));
}

static D3D12_TEXTURE_COPY_LOCATION
at(MTLD3D12Resource &r, UINT sub) {
  D3D12_TEXTURE_COPY_LOCATION l{};
  l.pResource = &r, l.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX, l.SubresourceIndex = sub;
  return l;
}

// One part to another, and nothing else is touched.
static void
region(const char *what, DXGI_FORMAT sf, D3D12_RESOURCE_FLAGS sflags, UINT from, unsigned splane, DXGI_FORMAT df,
       D3D12_RESOURCE_FLAGS dflags, UINT to, unsigned dplane, Shape shape, const D3D12_BOX *box = nullptr, UINT x = 0,
       UINT y = 0) {
  auto s = make(sf, sflags, shape, 1), d = make(df, dflags, shape, 2), want = make(df, dflags, shape, 2);
  List l;
  auto a = at(*s, from), b = at(*d, to);
  l.CopyTextureRegion(&b, x, y, 0, &a, box);
  for (auto &c : l.allocator.commands)
    c();
  unsigned per = shape.levels * shape.layers;
  auto &i = s->texture->part(from % shape.levels, from % per / shape.levels, splane);
  auto &o = want->texture->part(to % shape.levels, to % per / shape.levels, dplane);
  D3D12_BOX all{0, 0, 0, i.width, i.height, 1};
  if (!box)
    box = &all;
  for (unsigned r = box->top; r < box->bottom; r++)
    memcpy(o.at(x, y + r - box->top, 0), i.at(box->left, r, 0), (box->right - box->left) * i.texel);
  result(what, same(*want->texture, *d->texture));
}

// Two parts of different sizes a texel: nothing may be sent.
static void
no_region(const char *what, DXGI_FORMAT sf, D3D12_RESOURCE_FLAGS sflags, UINT from, DXGI_FORMAT df,
          D3D12_RESOURCE_FLAGS dflags, UINT to, Shape shape) {
  auto s = make(sf, sflags, shape, 1), d = make(df, dflags, shape, 2), before = make(df, dflags, shape, 2);
  List l;
  auto a = at(*s, from), b = at(*d, to);
  l.CopyTextureRegion(&b, 0, 0, 0, &a, nullptr);
  for (auto &c : l.allocator.commands)
    c();
  result(what, !blits && same(*before->texture, *d->texture));
}

} // namespace dxmt

int
main() {
  using namespace dxmt;
  const Shape many{37, 21, 3, 4};
  whole("typeless depth to typeless colour", DXGI_FORMAT_R32_TYPELESS, DEPTH, DXGI_FORMAT_R32_TYPELESS, NONE);
  whole("typeless colour to typeless depth", DXGI_FORMAT_R32_TYPELESS, NONE, DXGI_FORMAT_R32_TYPELESS, DEPTH);
  whole("D32 to R32_FLOAT, 3 slices of 4 levels", DXGI_FORMAT_D32_FLOAT, DEPTH, DXGI_FORMAT_R32_FLOAT, NONE, many);
  whole("R32_FLOAT to D32, 3 slices of 4 levels", DXGI_FORMAT_R32_FLOAT, NONE, DXGI_FORMAT_D32_FLOAT, DEPTH, many);
  whole("typeless 16 bits, depth to colour", DXGI_FORMAT_R16_TYPELESS, DEPTH, DXGI_FORMAT_R16_TYPELESS, NONE, many);
  whole("R16_UNORM to D16", DXGI_FORMAT_R16_UNORM, NONE, DXGI_FORMAT_D16_UNORM, DEPTH, many);
  whole("R32_UINT to R32_FLOAT", DXGI_FORMAT_R32_UINT, NONE, DXGI_FORMAT_R32_FLOAT, NONE, many);
  whole("RGBA8 to its sRGB form, a volume", DXGI_FORMAT_R8G8B8A8_TYPELESS, NONE, DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, NONE,
        {16, 16, 8, 4, 1, true});
  whole("BC1 to its sRGB form", DXGI_FORMAT_BC1_TYPELESS, NONE, DXGI_FORMAT_BC1_UNORM_SRGB, NONE, {32, 32, 2, 6});
  whole("the same format", DXGI_FORMAT_R32G8X24_TYPELESS, DEPTH, DXGI_FORMAT_R32G8X24_TYPELESS, DEPTH, many);
  nothing("texels of two sizes copy nothing", DXGI_FORMAT_D32_FLOAT, {}, DXGI_FORMAT_R16_UINT, {});
  nothing("two extents copy nothing", DXGI_FORMAT_D32_FLOAT, {}, DXGI_FORMAT_R32_FLOAT, {36, 21});
  nothing("four samples copy nothing", DXGI_FORMAT_D32_FLOAT, {32, 32, 1, 1, 4}, DXGI_FORMAT_R32_FLOAT, {32, 32, 1, 1, 4});

  region("one part, D32 to R32", DXGI_FORMAT_R32_TYPELESS, DEPTH, 5, 0, DXGI_FORMAT_R32_TYPELESS, NONE, 9, 0, many);
  region("one part, R16 to D16", DXGI_FORMAT_R16_TYPELESS, NONE, 2, 0, DXGI_FORMAT_D16_UNORM, DEPTH, 6, 0, many);
  const D3D12_BOX box{3, 5, 0, 20, 17, 1};
  region("a box, D32 to R32", DXGI_FORMAT_D32_FLOAT, DEPTH, 0, 0, DXGI_FORMAT_R32_FLOAT, NONE, 4, 0, many, &box, 7, 2);
  region("the depth of D32S8 to R32", DXGI_FORMAT_R32G8X24_TYPELESS, DEPTH, 1, 0, DXGI_FORMAT_R32_FLOAT, NONE, 1, 0, many);
  region("the stencil of D32S8 to R8", DXGI_FORMAT_R32G8X24_TYPELESS, DEPTH, 13, 1, DXGI_FORMAT_R8_UINT, NONE, 1, 0, many);
  region("colour to colour", DXGI_FORMAT_R32_UINT, NONE, 1, 0, DXGI_FORMAT_R32_FLOAT, NONE, 1, 0, many);
  region("the depth of D32S8 to D32", DXGI_FORMAT_R32G8X24_TYPELESS, DEPTH, 2, 0, DXGI_FORMAT_D32_FLOAT, DEPTH, 6, 0, many);
  no_region("the depth of D32S8 to D16", DXGI_FORMAT_R32G8X24_TYPELESS, DEPTH, 1, DXGI_FORMAT_D16_UNORM, DEPTH, 1, many);
  no_region("D16 to the depth of D32S8", DXGI_FORMAT_D16_UNORM, DEPTH, 1, DXGI_FORMAT_R32G8X24_TYPELESS, DEPTH, 1, many);
  no_region("the stencil of D32S8 to D32", DXGI_FORMAT_R32G8X24_TYPELESS, DEPTH, 13, DXGI_FORMAT_D32_FLOAT, DEPTH, 1, many);
  no_region("D16 to the stencil of D32S8", DXGI_FORMAT_D16_UNORM, DEPTH, 1, DXGI_FORMAT_R32G8X24_TYPELESS, DEPTH, 13, many);
  no_region("the stencil of D32S8 to R32", DXGI_FORMAT_R32G8X24_TYPELESS, DEPTH, 13, DXGI_FORMAT_R32_FLOAT, NONE, 1, many);
  region("D32 to D32", DXGI_FORMAT_D32_FLOAT, DEPTH, 1, 0, DXGI_FORMAT_D32_FLOAT, DEPTH, 1, 0, many);
  printf("copy_test: %s\n", failed ? "FAIL" : "PASS");
  return failed != 0;
}
