// SPDX-License-Identifier: MIT
// What the command list records for indirect dispatches, run in order on the
// CPU: does every dispatch see the counts of its own time? The driver puts a
// barrier before every dispatch, so programs that forget theirs work, and the
// check of the counts must not change that. Built by dispatch-guard.py.
#include "../pvg_dispatch_guard.hpp"
#include <cassert>
#include <cstdio>
#include <deque>
#include <functional>
#include <memory>
#include <utility>
#include <vector>

using namespace dxmt;
typedef unsigned UINT;
typedef uint64_t UINT64;
typedef uint64_t obj_handle_t;

extern "C" void run_dxmt_dispatch_guard(uint32_t *slots, uint32_t i);

enum { WMTComputeCommandSetPSO, WMTComputeCommandSetBuffer, WMTComputeCommandDispatch, WMTComputeCommandDispatchIndirect };
struct wmtcmd_compute_setpso { int type; obj_handle_t pso; struct { uint64_t w, h, d; } threadgroup_size; };
struct wmtcmd_compute_setbuffer { int type; obj_handle_t buffer; uint64_t offset; uint8_t index; };
struct wmtcmd_compute_dispatch { int type; struct { uint64_t width, height, depth; } size; };
struct wmtcmd_compute_dispatch_indirect { int type; obj_handle_t indirect_args_buffer; uint64_t indirect_args_offset; };
struct ComputeEncoderData {};
enum class EncoderType { Null, Compute };
enum class DirtyState { ComputeRootArguments, ComputeRootSignature, ComputePipelineState };
constexpr size_t kDrawHeapBytes = 65536;

struct Memory {
  uint32_t *words;
  size_t bytes;
  Memory *current() { return this; }
  uint64_t gpuAddress() { return (uint64_t)words; }
  obj_handle_t buffer() { return (obj_handle_t)words; }
  uint64_t length() { return bytes; }
};
struct MTLD3D12Resource { Memory *buffer; };

struct Allocator {
  ComputeEncoderData pass, *encoder_current = nullptr;
  std::vector<uint64_t> heap = std::vector<uint64_t>(1 << 16);
  uint64_t used = 0;
  obj_handle_t gpu_heap_buffer_ = (obj_handle_t)heap.data();
  std::vector<std::function<void(struct List &)>> commands;
  std::vector<std::shared_ptr<void>> records;
  unsigned notes = 0;

  bool ReserveGPUHeap(size_t) { return true; }
  std::pair<void *, uint64_t> AllocateGPUHeap(size_t bytes, size_t align) {
    used = (used + align - 1) / align * align;
    auto at = used;
    used += bytes;
    assert(used <= heap.size() * 8);
    return {(char *)heap.data() + at, at};
  }
  void NoteGuard(const uint32_t *, uint64_t, bool) { notes++; }
  template <typename T> T &EncodeComputeCommand();
};

template <> wmtcmd_compute_setpso &Allocator::EncodeComputeCommand();
template <> wmtcmd_compute_setbuffer &Allocator::EncodeComputeCommand();
template <> wmtcmd_compute_dispatch &Allocator::EncodeComputeCommand();
template <> wmtcmd_compute_dispatch_indirect &Allocator::EncodeComputeCommand();

struct List {
  Allocator allocator, *allocator_ = &allocator;
  struct Device { obj_handle_t GetDispatchGuardPipeline() { return 1; } } device, *device_ = &device;
  struct Pipeline { uint64_t shader_id = 1; } pipeline, *pso_compute_ = &pipeline;
  struct Dirty { template <typename... T> void set(T...) {} } dirty_state_;
  EncoderType list_current_encoder_type_ = EncoderType::Null;
  bool ray_sequence_ = false;
  // While running: is the check bound, and its slots.
  bool checking = false;
  uint32_t *slots = nullptr;
  std::vector<std::vector<uint32_t>> ran;
  std::deque<std::function<void()>> effects; // of the application's dispatches, in order

  template <typename T> T *StartCommandListPass() {
    list_current_encoder_type_ = EncoderType::Compute;
    return allocator.encoder_current = &allocator.pass;
  }
  bool PreDispatch() {
    if (list_current_encoder_type_ != EncoderType::Compute)
      StartCommandListPass<ComputeEncoderData>();
    allocator.commands.push_back([](List &l) { l.checking = false; });
    return true;
  }

#include "d3d12_command_list_dispatch_guard.inc"

  // DispatchRays: another dispatch of the application in this pass.
  void Rays(std::function<void()> effect) {
    PreDispatch();
    allocator.commands.push_back([effect](List &) { effect(); });
  }
  void Indirect(Memory &memory, uint64_t offset, unsigned commands = 1, std::function<void()> effect = [] {}) {
    MTLD3D12Resource resource{&memory};
    ExecuteIndirectDispatch(commands, 12, &resource, offset);
    for (unsigned i = 0; i < commands; i++)
      effects.push_back(i ? [] {} : effect);
  }
  void Run() {
    auto later = effects;
    ran.clear();
    for (auto &c : allocator.commands)
      c(*this);
    effects = later;
  }
};

template <> wmtcmd_compute_setpso &Allocator::EncodeComputeCommand() {
  auto r = std::make_shared<wmtcmd_compute_setpso>();
  commands.push_back([r](List &l) { l.checking = r->pso == 1; });
  records.push_back(r);
  return *r;
}
template <> wmtcmd_compute_setbuffer &Allocator::EncodeComputeCommand() {
  auto r = std::make_shared<wmtcmd_compute_setbuffer>();
  commands.push_back([r](List &l) { l.slots = (uint32_t *)(r->buffer + r->offset); });
  records.push_back(r);
  return *r;
}
template <> wmtcmd_compute_dispatch &Allocator::EncodeComputeCommand() {
  auto r = std::make_shared<wmtcmd_compute_dispatch>();
  commands.push_back([r](List &l) {
    assert(l.checking);
    for (uint32_t i = 0; i < r->size.width; i++)
      run_dxmt_dispatch_guard(l.slots, i);
  });
  records.push_back(r);
  return *r;
}
template <> wmtcmd_compute_dispatch_indirect &Allocator::EncodeComputeCommand() {
  auto r = std::make_shared<wmtcmd_compute_dispatch_indirect>();
  commands.push_back([r](List &l) {
    assert(!l.checking);
    auto *g = (const uint32_t *)(r->indirect_args_buffer + r->indirect_args_offset);
    l.ran.push_back({g[0], g[1], g[2]});
    auto effect = l.effects.front();
    l.effects.pop_front();
    if (g[0])
      effect();
  });
  records.push_back(r);
  return *r;
}

static unsigned failed;

static void
expect(List &l, const char *what, std::vector<std::vector<uint32_t>> want) {
  l.Run();
  bool ok = l.ran == want;
  failed += !ok;
  printf("%s %s: ran", ok ? "ok  " : "FAIL", what);
  for (size_t i = 0; i < l.ran.size() && i < 4; i++)
    printf(" %u x %u x %u", l.ran[i][0], l.ran[i][1], l.ran[i][2]);
  puts("");
}

int
main() {
  uint32_t a[3] = {8, 1, 1}, b[3];
  Memory first{a, sizeof(a)}, second{b, sizeof(b)};
  auto write = [&](uint32_t x) { return [&b, x] { b[0] = x, b[1] = b[2] = 1; }; };
  auto clear = [&] { b[0] = b[1] = b[2] = 0; };
  {
    List l;
    clear();
    l.Indirect(first, 0);
    l.Rays(write(5));
    l.Indirect(second, 0);
    expect(l, "counts written by rays", {{8, 1, 1}, {5, 1, 1}});
    clear(); // a list can be executed twice
    expect(l, "the same list again", {{8, 1, 1}, {5, 1, 1}});
  }
  {
    List l;
    clear();
    l.Indirect(first, 0, 1, write(6));
    l.Indirect(second, 0);
    expect(l, "counts written by an indirect dispatch", {{8, 1, 1}, {6, 1, 1}});
  }
  {
    List l;
    clear();
    l.Indirect(first, 0);
    l.Rays(write(70000));
    l.Indirect(second, 0);
    expect(l, "too many groups written by rays", {{8, 1, 1}, {0, 0, 0}});
  }
  {
    // More commands than one check takes, and the last ones past the end.
    std::vector<uint32_t> many;
    std::vector<std::vector<uint32_t>> want;
    for (uint32_t i = 1; i <= 70; i++) {
      many.insert(many.end(), {i, 1, 1});
      want.push_back({i, 1, 1});
    }
    Memory memory{many.data(), many.size() * 4};
    List l;
    l.Indirect(memory, 0, 75);
    expect(l, "70 commands in one call", want);
    assert(l.allocator.notes == 70);
    List odd;
    odd.Indirect(memory, 2, 1);
    odd.Indirect(memory, many.size() * 4 - 8, 1);
    expect(odd, "a bad offset and one past the end", {});
  }
  printf("dispatch_list_test: %s\n", failed ? "FAIL" : "PASS");
  return failed != 0;
}
