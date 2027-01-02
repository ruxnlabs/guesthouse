// SPDX-License-Identifier: MIT
//
// Which kind of pipeline CreateGraphicsPipelineState makes, and what a draw with one does that is left out.
// left-out.py cuts the driver's code into choice.inc, pass.inc and predraw.inc.
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <functional>
#include <map>
#include <mutex>
#include <utility>
#include <vector>

#define STDMETHODCALLTYPE
using HRESULT = int32_t;
using REFIID = int;
using obj_handle_t = uint64_t;
constexpr HRESULT S_OK = 0, E_NOTIMPL = (HRESULT)0x80004001;
#define FAILED(hr) ((hr) < 0)
static int warnings;
#define WARN(...) warnings++
#define PVG_LENS(kind, detail) ++left_out
static unsigned left_out;

static unsigned
GetEnvironmentVariableA(const char *name, char *value, unsigned size) {
  const char *v = getenv(name);
  if (!v)
    return 0;
  if (strlen(v) >= size)
    return strlen(v) + 1;
  strcpy(value, v);
  return strlen(v);
}

struct D3D12_SHADER_BYTECODE { const void *pShaderBytecode; };
enum { D3D12_CONSERVATIVE_RASTERIZATION_MODE_OFF, D3D12_CONSERVATIVE_RASTERIZATION_MODE_ON };
struct D3D12_GRAPHICS_PIPELINE_STATE_DESC {
  D3D12_SHADER_BYTECODE VS, PS, DS, HS, GS;
  struct { unsigned NumEntries; } StreamOutput;
  struct { int ConservativeRaster; } RasterizerState;
};
namespace WMT {
struct RenderPipelineState {
  obj_handle_t handle = 0;
  operator bool() const { return handle; }
};
template <typename T> struct Reference : T {};
}
struct RenderEncoderData {
  unsigned dsv_planar_flags = 0, render_target_count = 0;
  struct { bool attachment; } colors[8] = {};
};
struct MTLD3D12Device {};
static bool RuxnKosmHasMesh() { return true; }
static void InitReturnPtr(void **p) { *p = nullptr; }

template <typename T> struct Com {
  T *p = nullptr;
  Com() = default;
  Com(T *q) : p(q) {}
  T *operator->() { return p; }
};

struct MTLD3D12GraphicsPipelineStateImpl {
  const char *kind;
  WMT::RenderPipelineState pso;
  uint32_t slot_mask = 9;
  bool rasterizer = false;
  struct Pipeline {
    obj_handle_t base;
    unsigned mask;
    std::function<WMT::Reference<WMT::RenderPipelineState>(unsigned)> build;
    std::map<unsigned, WMT::Reference<WMT::RenderPipelineState>> variants;
  };
  std::vector<Pipeline> pipelines;
  std::mutex pipeline_mutex;
  MTLD3D12GraphicsPipelineStateImpl(MTLD3D12Device *, const char *k = "plain") : kind(k) {}
  virtual ~MTLD3D12GraphicsPipelineStateImpl() = default;
  virtual HRESULT Initialize(const D3D12_GRAPHICS_PIPELINE_STATE_DESC *) { pso.handle = 1; return S_OK; }
  void InitializeRasterizerState(const D3D12_GRAPHICS_PIPELINE_STATE_DESC *) { rasterizer = true; }
  HRESULT QueryInterface(REFIID, void **out) { *out = this; return S_OK; }
  WMT::RenderPipelineState GetRenderPipelineVariant(int) { return pso; }
#include "pass.inc"
};
#define KIND(name, text, result)                                                                                       \
  struct name : MTLD3D12GraphicsPipelineStateImpl {                                                                    \
    name(MTLD3D12Device *d) : MTLD3D12GraphicsPipelineStateImpl(d, text) {}                                            \
    HRESULT Initialize(const D3D12_GRAPHICS_PIPELINE_STATE_DESC *) override { pso.handle = 1; return result; }         \
  };
KIND(MTLD3D12ConservativePipelineStateImpl, "conservative", S_OK)
KIND(MTLD3D12GeometryComputePipelineStateImpl, "geometry in compute", S_OK)
KIND(MTLD3D12TessellationGraphicsPipelineStateImpl, "tessellation", S_OK)
KIND(MTLD3D12TessellationNativePipelineStateImpl, "native tessellation", S_OK)
KIND(MTLD3D12GeometryGraphicsPipelineStateImpl, "geometry", E_NOTIMPL) // as it answers with a hull shader

#include "choice.inc"

enum class DrawCallStatus { Invalid, Ordinary };
enum class DirtyState { GraphicsPipelineState };
struct List {
  List(MTLD3D12GraphicsPipelineStateImpl *pso) : pso_graphics_(pso) {}
  MTLD3D12GraphicsPipelineStateImpl *pso_graphics_;
  int topology_ = 0;
  RenderEncoderData pass_;
  struct { void *encoder_current; } a_{&pass_}, *allocator_ = &a_;
  struct { bool test(DirtyState) { return true; } } dirty_state_;
  DrawCallStatus
  PreDraw() {
#include "predraw.inc"
    }
    return DrawCallStatus::Ordinary;
  }
};

int
main(int, char **argv) {
  const bool on = !strcmp(argv[1], "on");
  MTLD3D12Device device;
  int bad = 0;
  const D3D12_SHADER_BYTECODE code{"x"}, none{};
  auto check = [&](const char *what, D3D12_GRAPHICS_PIPELINE_STATE_DESC d, const char *kind, bool draws) {
    void *out;
    HRESULT hr = CreateGraphicsPipelineState(&device, &d, 0, &out);
    auto *pso = static_cast<MTLD3D12GraphicsPipelineStateImpl *>(out);
    bool ok = kind ? !hr && pso && !strcmp(pso->kind, kind) : hr == E_NOTIMPL && !pso;
    if (ok && kind) {
      List list(pso);
      ok = (list.PreDraw() == DrawCallStatus::Ordinary) == draws && (draws || (!pso->slot_mask && pso->rasterizer));
    }
    printf("%s switch %s, %s: %s\n", ok ? "ok  " : "FAIL", on ? "on" : "off", what, hr ? "an error" : pso->kind);
    bad |= !ok;
  };
  check("vertex shader alone", {code, code, none, none, none, {}, {}}, "plain", true);
  check("with a geometry shader", {code, code, none, none, code, {}, {}}, "plain", true);
  check("with tessellation", {code, code, code, code, none, {}, {}}, "tessellation", true);
  check("conservative", {code, code, none, none, code, {}, {1}}, "conservative", true);
  const int before = warnings;
  for (int i = 0; i < 2; i++)
    check("with both", {code, none, code, code, code, {}, {}}, on ? "plain" : nullptr, !on);
  if (left_out != (on ? 2u : 0u))
    puts("FAIL Lens counts every omission"), bad = 1;
  if (warnings - before != on)
    puts("FAIL the log says it once"), bad = 1;
  return bad;
}
