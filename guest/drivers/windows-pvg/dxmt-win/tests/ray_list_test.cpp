// SPDX-License-Identifier: MIT
// Random programs through DXMT's own code: what the command list records for
// DispatchRays and ExecuteIndirect, and what the queue makes of it. The device
// here forgets all state with every encoder and runs a command buffer only when
// somebody waits for it. Every launch must run once, in its turn, with the
// kernel, the root arguments and the samplers of its moment. Built by
// ray-launch.py, which cuts the code out of the patched source.
#include "../pvg_dispatch_guard.hpp"
#include "../pvg_lens.hpp"
#include "../pvg_dxr_kernels.hpp"
#include "../pvg_ray_launch.hpp"
#include "winemetal.h"
inline WMTResourceOptions operator|(WMTResourceOptions a, WMTResourceOptions b) {
  return WMTResourceOptions(uint64_t(a) | uint64_t(b));
}
#include "airconv_public.h"
#include "d3d12_gpu_heap.hpp"
#include <array>
#include <atomic>
#include <cassert>
#include <chrono>
#include <condition_variable>
#include <cstdio>
#include <deque>
#include <map>
#include <random>
#include <sstream>
#include <thread>
#include <tuple>

extern "C" void run_ray_ask(const void *, void *, uint32_t);
extern "C" void run_expand(const void *, const void *, const void *, void *, void *, uint32_t);

typedef unsigned UINT;
typedef uint64_t UINT64;
#define STDMETHODCALLTYPE
#define PVG_RT_PARALLEL 201

static int failed;
#define CHECK(x) ((x) ? (void)0 : (void)(failed++ < 10 && printf("FAIL line %d: %s\n", __LINE__, #x)))

struct D3D12_GPU_VIRTUAL_ADDRESS_RANGE { uint64_t StartAddress, SizeInBytes; };
struct D3D12_GPU_VIRTUAL_ADDRESS_RANGE_AND_STRIDE { uint64_t StartAddress, SizeInBytes, StrideInBytes; };
struct D3D12_DISPATCH_RAYS_DESC {
  D3D12_GPU_VIRTUAL_ADDRESS_RANGE RayGenerationShaderRecord;
  D3D12_GPU_VIRTUAL_ADDRESS_RANGE_AND_STRIDE MissShaderTable, HitGroupTable, CallableShaderTable;
  UINT Width, Height, Depth;
};
static_assert(sizeof(D3D12_DISPATCH_RAYS_DESC) == 104);
enum { D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH, D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH_RAYS, D3D12_INDIRECT_ARGUMENT_TYPE_DRAW_INDEXED };

// ---- the device: addresses are pointers, handles too
struct Event {
  uint32_t kernel, constant, sampler, width;
  uint64_t groups;
  bool operator==(const Event &o) const { return !memcmp(this, &o, sizeof(o)); }
};
constexpr uint32_t kAsk = 1000, kExpand = 1001, kWriter = 2000; // pipelines; below 1000: ray kernels
constexpr size_t kDrawHeapBytes = 0x40000; // d3d12_command_list_gs_compute.inc
constexpr uint64_t kRootQwords = 3, kLockTable = 2;
static uint32_t tables[8][8]; // shader records
static std::vector<Event> ran;
static unsigned gaveUp, afterwards; // how often, and command buffers since
static unsigned handed;
static unsigned failing; // this command buffer from now on ends with an error

static void
write_table(uint32_t constant) {
  tables[constant & 7][0] = (constant >> 3) % 7;
}

struct EncoderState {
  uint64_t pso = 0, buffers[32] = {};
  WMTSize group{};

  void
  dispatch(uint64_t x, uint64_t y, uint64_t z) {
    auto *root = reinterpret_cast<const uint64_t *>(buffers[SM50_BINDING_INDEX_ROOT_ARGUMENTS]);
    CHECK(pso);
    if (pso == kAsk) {
      CHECK(group.width == 1);
      for (uint32_t i = 0; i < x; ++i)
        run_ray_ask(reinterpret_cast<void *>(buffers[0]), reinterpret_cast<void *>(buffers[1]), i);
    } else if (pso == kExpand) {
      for (uint32_t i = 0; i < x * 64; ++i)
        run_expand(reinterpret_cast<void *>(buffers[0]), reinterpret_cast<void *>(buffers[1]), reinterpret_cast<void *>(buffers[2]),
                   reinterpret_cast<void *>(buffers[3]), reinterpret_cast<void *>(buffers[4]), i);
    } else if (pso == kWriter) {
      CHECK(root);
      if (root)
        write_table(uint32_t(root[0]));
    } else if (x && y && z) {
      auto *samplers = reinterpret_cast<const uint32_t *>(buffers[SM50_BINDING_INDEX_STATIC_SAMPLERS]);
      CHECK(root && samplers && group.width == 16 && group.height == 4);
      if (!root || !samplers)
        return;
      auto *record = reinterpret_cast<uint32_t *>(root[kLockTable]);
      D3D12_DISPATCH_RAYS_DESC d;
      memcpy(&d, record, sizeof(d));
      // Whatever changes meanwhile, the groups are those of the rays it reads.
      CHECK(x * y * z == uint64_t((d.Width + 15) / 16) * ((d.Height + 3) / 4) * d.Depth);
      auto shader = d.RayGenerationShaderRecord.StartAddress
                        ? *reinterpret_cast<const uint32_t *>(d.RayGenerationShaderRecord.StartAddress) : 0;
      if (shader == pso) {
        ran.push_back({shader, uint32_t(root[0]), samplers[0], d.Width, x * y * z});
      } else if (pso <= 3) { // a kernel for one shader of several says so
        record[26] = 1;
        CHECK(!"a launch met a foreign record");
      }
    }
  }
};

// Another queue's thread comes in once, while this one waits for the GPU or a
// kernel is made.
static std::function<void()> whileWaiting, whileBuilding;
static void
meanwhile(std::function<void()> &f) {
  if (auto now = std::exchange(f, nullptr))
    now();
}

struct Commands {
  std::atomic_uint64_t *places; // the queue's, counted down when one is free
  std::vector<std::function<void(EncoderState &)>> list; // an empty one begins an encoder
  bool committed = false, done = false, failed = false;
  void
  run() {
    if (done || !committed)
      return;
    done = true;
    --*places;
    failed = failing && !--failing; // everything ran, and yet it is lost
    EncoderState state;
    for (auto &c : list)
      if (c)
        c(state);
      else
        state = {};
  }
};
static std::deque<std::shared_ptr<Commands>> pending;

namespace WMT {
struct Object {};
struct Fence {};
struct Buffer {
  obj_handle_t handle = 0;
  operator obj_handle_t() const { return handle; }
};
struct ComputePipelineState {
  obj_handle_t handle = 0;
  operator obj_handle_t() const { return handle; }
};
template <typename T> struct Reference : T {
  Reference() = default;
  Reference(const T &t) : T(t) {}
  Reference(std::nullptr_t) {}
};
struct ComputeCommandEncoder {
  std::shared_ptr<Commands> to;
  std::shared_ptr<bool> open;
  void waitForFence(const Fence &) {}
  void updateFence(const Fence &) {}
  void endEncoding() { CHECK(*open); *open = false; }
  void
  encodeCommands(const wmtcmd_compute_nop *head) {
    CHECK(*open && !to->committed);
    for (auto *c = reinterpret_cast<const wmtcmd_base *>(head); c; c = static_cast<const wmtcmd_base *>(c->next.ptr))
      switch (int(c->type)) {
      case WMTComputeCommandNop:
        break;
      case WMTComputeCommandSetPSO:
        to->list.push_back([p = *reinterpret_cast<const wmtcmd_compute_setpso *>(c)](EncoderState &s) {
          s.pso = p.pso;
          s.group = p.threadgroup_size;
        });
        break;
      case WMTComputeCommandSetBuffer:
        to->list.push_back([p = *reinterpret_cast<const wmtcmd_compute_setbuffer *>(c)](EncoderState &s) {
          s.buffers[p.index] = p.buffer + p.offset;
        });
        break;
      case WMTComputeCommandSetBytes: {
        auto &p = *reinterpret_cast<const wmtcmd_compute_setbytes *>(c);
        CHECK(p.length <= 4096);
        auto *from = static_cast<const uint64_t *>(p.bytes.ptr);
        auto copy = std::make_shared<std::vector<uint64_t>>(from, from + p.length / 8);
        to->list.push_back([copy, index = p.index](EncoderState &s) { s.buffers[index] = uint64_t(copy->data()); });
        break;
      }
      case WMTComputeCommandDispatch:
      case PVG_RT_PARALLEL:
        to->list.push_back([p = *reinterpret_cast<const wmtcmd_compute_dispatch *>(c)](EncoderState &s) {
          s.dispatch(p.size.width, p.size.height, p.size.depth);
        });
        break;
      case WMTComputeCommandDispatchIndirect:
        to->list.push_back([p = *reinterpret_cast<const wmtcmd_compute_dispatch_indirect *>(c)](EncoderState &s) {
          auto *n = reinterpret_cast<const uint32_t *>(p.indirect_args_buffer + p.indirect_args_offset);
          s.dispatch(n[0], n[1], n[2]);
        });
        break;
      default:
        CHECK(!"a command nobody expects");
      }
  }
};
// Copies: one command that writes a table.
struct BlitCommandEncoder {
  std::shared_ptr<Commands> to;
  void waitForFence(const Fence &) {}
  void updateFence(const Fence &) {}
  void endEncoding() {}
  template <typename T> void
  encodeCommands(const T *head) {
    to->list.push_back([what = head->what](EncoderState &) { write_table(what); });
  }
};
struct CommandBuffer {
  std::shared_ptr<Commands> commands;
  BlitCommandEncoder blitCommandEncoder() { return {commands}; }
  ComputeCommandEncoder
  computeCommandEncoder(bool) {
    commands->list.push_back(nullptr);
    return {commands, std::make_shared<bool>(true)};
  }
  void
  commit() { // winemetal hands nothing over any more once the device is given up
    commands->committed = true;
    commands->done = gaveUp;
    afterwards += gaveUp;
    if (gaveUp)
      --*commands->places; // counted up right after this
    pending.push_back(commands);
    ++handed;
  }
  int status() const { return commands->failed ? WMTCommandBufferStatusError : commands->done ? WMTCommandBufferStatusCompleted : WMTCommandBufferStatusCommitted; }
  void
  waitUntilCompleted() {
    while (!pending.empty() && !commands->done) {
      pending.front()->run();
      pending.pop_front();
    }
    meanwhile(whileWaiting);
  }
};
struct CommandQueue {
  std::atomic_uint64_t *places = nullptr;
  CommandBuffer commandBuffer() { return {std::make_shared<Commands>(places)}; }
};
inline Object MakeAutoreleasePool() { return {}; }
} // namespace WMT

extern "C" void
RuxnKosmGiveUp(const char *) {
  ++gaveUp;
}
extern "C" bool RuxnKosmGpuLost(void) { return gaveUp; }

namespace dxmt {
using mutex = std::mutex;
struct shared_mutex { // tells whether somebody has to wait
  std::mutex lock_;
  std::condition_variable changed;
  int users = 0; // -1: alone
  std::atomic<int> waiting = 0;
  void
  take(bool alone) {
    std::unique_lock guard(lock_);
    auto free = [&] { return alone ? !users : users >= 0; };
    if (!free()) {
      ++waiting;
      changed.wait(guard, free);
      --waiting;
    }
    alone ? users = -1 : ++users;
  }
  void
  give() {
    std::lock_guard guard(lock_);
    users = users < 0 ? 0 : users - 1;
    changed.notify_all();
  }
  void lock() { take(true); }
  void unlock() { give(); }
  void lock_shared() { take(false); }
  void unlock_shared() { give(); }
};
#define WARN(...) ((void)0)
#define PVG_LENS(kind, detail) ((void)0)
#define ERR(...) ((void)0)

template <typename T, bool = true> struct Com {
  T *p = nullptr;
  Com(T *p = nullptr) : p(p) {}
  T *ptr() const { return p; }
  T *operator->() const { return p; }
  explicit operator bool() const { return p; }
};
struct ID3D12PipelineState {};
struct ID3D12StateObject {};
struct ID3D12RootSignature {};
struct ID3D12Resource {};
struct MTLD3D12ComputePipelineState : ID3D12PipelineState {
  obj_handle_t pso = 0;
  WMTSize threadgroup_size{};
  uint64_t shader_id = 0;
};
struct MTLD3D12RootSignature : ID3D12RootSignature {
  static constexpr uint32_t NoHeapQword = ~0u;
  uint32_t UploadQwords = kRootQwords, ResourceHeapQword = NoHeapQword, SamplerHeapQword = NoHeapQword,
           LockTableQword = kLockTable, NumStaticSamplers = 1;
  uint64_t samplers[4 * 2032] = {77}, *EncodedStaticSamplers = samplers;
};
struct MTLD3D12CommandSignature {
  struct ExpandOp { uint32_t SrcWord, DstWord, Words; };
  int CommandType = D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH_RAYS;
  uint32_t ByteStride = 0, DrawSrcWord = 0, DrawWords = 3;
  std::vector<ExpandOp> ExpandOps;
};
struct BufferAllocation {
  void *data = nullptr;
  uint64_t bytes = 0;
  BufferAllocation *current() { return this; }
  uint64_t gpuAddress() const { return uint64_t(data); }
  obj_handle_t buffer() const { return uint64_t(data); }
  uint64_t length() const { return bytes; }
  struct Flags { bool test(int) const { return false; } };
  Flags flags() const { return {}; }
};
struct BufferAllocationFlag { static constexpr int CpuInvisible = 1; };
struct MTLD3D12Resource : ID3D12Resource { BufferAllocation *buffer = nullptr; };
struct PassBindingSnapshot;
struct PassResourceNode;

#include "ray-types.inc"

static MTLD3D12ComputePipelineState pipelines[8], writer;

struct MTLD3D12Device {
  uint32_t failing = 0; // a shader whose kernel cannot be made
  std::vector<std::vector<uint64_t>> buffers;
  std::mutex buffers_lock;
  shared_mutex hand_over;
  shared_mutex &GetHandOverMutex() { return hand_over; }
  DXRKernels<RayPipeline> kernels{[this](auto &k) {
    uint32_t id = k.only ? k.only : k.parts.shaders[0].selector;
    k.pipeline = {{WMT::ComputePipelineState{pipelines[id].pso}}, pipelines[id].threadgroup_size};
    meanwhile(whileBuilding);
    return id != failing;
  }, [](DXRLibrary &l) {
    l.shaders = {{l.bytes[0], PVG_DXR_RAYGEN, 0}};
    return true;
  }, [] { return false; }};
  WMT::ComputePipelineState GetIndirectExpandPipeline() { return {kExpand}; }
  WMT::ComputePipelineState GetHelperKernel(const char *) { return {kAsk}; }
  DXRKernels<RayPipeline> &GetRayKernels() { return kernels; }
  uint64_t GetLockTableAddress() { return 5; }
  BufferAllocation *LookupBufferByVA(uint64_t, uint64_t, uint64_t *) { return nullptr; }
  MTLD3D12Device &GetMTLDevice() { return *this; }
  WMT::Buffer
  newBuffer(WMTBufferInfo &info) {
    std::lock_guard guard(buffers_lock);
    buffers.emplace_back(info.length / 8 + 1);
    info.memory.set(buffers.back().data());
    return {uint64_t(buffers.back().data())};
  }
};

struct StateObject : MTLD3D12StateObject {
  RayVariant variant;
  RayVariant *Variant(ID3D12RootSignature *) override { return &variant; }
  ID3D12RootSignature *ImplicitRoot() override { return nullptr; }
};

struct wmtcmd_blit_what {
  wmtcmd_base head;
  uint32_t what;
};
struct BlitEncoderData : EncoderData {
  wmtcmd_blit_what cmd_head;
};

// The driver's own heap, in its real blocks. What nobody wrote is 0x55.
struct Allocator : GrowingGPUHeap<uint64_t, Allocator> {
  std::deque<std::vector<uint64_t>> blocks;
  bool
  NewGPUHeapBlock(uint64_t size, uint64_t &buffer, void *&mapped, uint64_t &address) {
    blocks.emplace_back(size / 8, 0x5555555555555555ull);
    mapped = blocks.back().data();
    buffer = address = uint64_t(mapped);
    return true;
  }
  std::deque<ComputeEncoderData> passes;
  std::deque<BlitEncoderData> copies;
  std::deque<std::vector<uint64_t>> arena;
  EncoderData *first = nullptr, *encoder_last = nullptr, *encoder_current = nullptr;
  std::vector<const uint32_t *> foreign;

  void
  append(EncoderData *e) {
    (encoder_last ? encoder_last->next : first) = e;
    encoder_last = encoder_current = e;
  }
  template <typename T> T *
  AllocateCommandData(size_t n) {
    arena.emplace_back((sizeof(T) * n + 7) / 8, 0xccccccccccccccccull);
    return reinterpret_cast<T *>(arena.back().data());
  }
  template <typename T> T &
  EncodeComputeCommand(ComputeEncoderData *into = nullptr) {
    auto *e = into ? into : static_cast<ComputeEncoderData *>(encoder_current);
    auto *c = AllocateCommandData<T>(1);
    e->cmd_tail->next.set(c);
    e->cmd_tail = reinterpret_cast<wmtcmd_base *>(c);
    c->next.set(nullptr);
    return *c;
  }
  ComputeEncoderData *InsertComputePassBeforeCurrent() { abort(); }
  void NoteGuard(const uint32_t *, uint64_t, bool) {}
  void NoteRays(const uint32_t *p) { foreign.push_back(p); }
};

static uint32_t
GetEnvironmentVariableA(const char *, char *value, size_t) {
  value[0] = '1';
  return 1;
}
enum class DirtyState { ComputeRootArguments, ComputeRootSignature, ComputePipelineState };
struct List {
  MTLD3D12Device *device_;
  Allocator allocator, *allocator_ = &allocator;
  struct {
    unsigned bits = 0;
    template <typename... T> void set(T... s) { ((bits |= 1u << int(s)), ...); }
    void clr(DirtyState s) { bits &= ~(1u << int(s)); }
    bool test(DirtyState s) { return bits >> int(s) & 1; }
  } dirty_state_;
  EncoderType list_current_encoder_type_ = EncoderType::Null;
  bool ray_sequence_ = false, cmdlist_valid_ = true;
  Com<MTLD3D12ComputePipelineState> pso_compute_;
  Com<MTLD3D12StateObject> ray_state_;
  RayVariant *ray_variant_ = nullptr;
  Com<MTLD3D12RootSignature> rootsig_compute_, rootsig_graphics_;
  uint64_t rootarg_compute_staging_[64] = {}, rootarg_graphics_staging_[64] = {}, compute_bound_mask_ = 0;
  uint64_t resource_heap_base_ = 0, sampler_heap_base_ = 0;
  ComputeEncoderData *expand_pass_ = nullptr;
  EncoderData *expand_before_ = nullptr;

  explicit List(MTLD3D12Device *d) : device_(d) { CHECK(allocator.ResetGPUHeap()); }
  static bool HoistExpansions() { return false; }
  template <typename... T> void RecordPassSnapshot(T &&...) {}
  static void LogLargeDispatch(uint32_t, uint32_t, uint32_t, uint64_t, bool) {}
  static bool DispatchUnusual(UINT, UINT, UINT) { return false; }
  template <typename T> T *
  StartCommandListPass() {
    ray_sequence_ = false;
    auto &e = allocator.passes.emplace_back();
    allocator.append(&e);
    list_current_encoder_type_ = EncoderType::Compute;
    return &e;
  }
  void
  SetPipelineState(ID3D12PipelineState *p) {
    ray_variant_ = nullptr;
    ray_state_ = nullptr;
    pso_compute_ = static_cast<MTLD3D12ComputePipelineState *>(p);
    dirty_state_.set(DirtyState::ComputePipelineState);
  }
  void SetComputeRootSignature(ID3D12RootSignature *) {}
  void
  Constant(uint32_t v) {
    rootarg_compute_staging_[0] = v;
    dirty_state_.set(DirtyState::ComputeRootArguments);
  }
  void Barrier() { ray_sequence_ = false; }
  void
  Copy(uint32_t what) {
    auto &e = allocator.copies.emplace_back();
    e.type = EncoderType::Blit;
    e.cmd_head.what = what;
    allocator.append(&e);
    list_current_encoder_type_ = EncoderType::Blit;
    ray_sequence_ = false;
  }

#include "d3d12_command_list_rays.inc"
#include "ray-list.inc"
};

struct ID3D12CommandList {};
struct MTLD3D12GraphicsCommandList : ID3D12CommandList {
  EncoderData *entry;
  uint32_t visibility_result_count = 1;
};
inline void PvgVisibilityBufferNext() {}
template <typename... T> static bool CollectPassResources(T &&...) { return false; }

constexpr auto kCommandQueueSize = 32u;
class MTLD3D12CommandQueueImpl {
public:
  MTLD3D12Device *device_;
  WMT::CommandQueue queue_;
  WMT::Fence fence_;
  std::atomic_uint64_t inflight_cmdbuf_seq_ = 1, inflight_cmdbuf_count_ = 0;
  struct InflightCommandBuffer {
    WMT::Reference<WMT::CommandBuffer> cmdbuf{};
    std::vector<WMT::Reference<WMT::Buffer>> visibility_buffers;
  };
  std::array<InflightCommandBuffer, kCommandQueueSize> inflight_cmdbuf_pool_;
  dxmt::mutex mutex_commit_;
  int table_walks_ = 0;

#include "ray-queue.inc"
#include "d3d12_command_queue_rays.inc"

  explicit MTLD3D12CommandQueueImpl(MTLD3D12Device *d) : device_(d) { queue_.places = &inflight_cmdbuf_count_; }

  // As the lists of a program's one call.
  void
  Execute(std::vector<EncoderData *> lists) {
    std::deque<MTLD3D12GraphicsCommandList> all;
    std::vector<ID3D12CommandList *> pointers;
    for (auto *entry : lists) {
      all.push_back({{}, entry});
      pointers.push_back(&all.back());
    }
    ExecuteCommandLists(UINT(pointers.size()), pointers.data());
  }
#include "ray-execute.inc"
  void
  Finish() {
    while (!pending.empty()) {
      pending.front()->run();
      pending.pop_front();
    }
    CHECK(!inflight_cmdbuf_count_);
  }
};
} // namespace dxmt

using namespace dxmt;

struct Program {
  std::mt19937 random;
  List list;
  // The same program, each call run at once by a kernel of all shaders.
  std::vector<std::function<void(std::vector<Event> &)>> plain;
  std::deque<std::vector<uint32_t>> arguments;
  std::deque<BufferAllocation> buffers;
  StateObject &several, &single;
  uint32_t constant = 0, object = 0;

  Program(uint32_t seed, MTLD3D12Device *d, StateObject &several, StateObject &single)
      : random(seed), list(d), several(several), single(single) {}
  uint32_t of(uint32_t n) { return random() % n; }

  D3D12_DISPATCH_RAYS_DESC
  desc() {
    D3D12_DISPATCH_RAYS_DESC d{};
    d.RayGenerationShaderRecord = {uint64_t(tables[of(8)]), 32};
    d.Width = 1 + of(100);
    d.Height = 1 + of(9);
    d.Depth = 1;
    return d;
  }
  void
  expect(D3D12_DISPATCH_RAYS_DESC d, uint32_t c) {
    plain.push_back([d, c, object = object](std::vector<Event> &out) {
      auto shader = *reinterpret_cast<const uint32_t *>(d.RayGenerationShaderRecord.StartAddress);
      if (d.Width && (object == 1 ? shader >= 1 && shader <= 3 : shader == 4))
        out.push_back({shader, c, 77, d.Width, uint64_t((d.Width + 15) / 16) * ((d.Height + 3) / 4)});
    });
  }

  void
  indirect() {
    // A root constant of its own for each command, then the rays.
    bool own = of(2);
    uint32_t n = 1 + of(5), words = own + (own ? 1 : 0) + 26;
    auto &a = arguments.emplace_back(n * words);
    MTLD3D12CommandSignature sig;
    sig.ByteStride = words * 4;
    sig.DrawSrcWord = words - 26 + 22;
    if (own)
      sig.ExpandOps.push_back({0, 0, 1});
    for (uint32_t i = 0; i < n; ++i) {
      auto d = desc();
      if (!of(5))
        d.Width = 0;
      uint32_t c = own ? of(1 << 16) : constant;
      if (own)
        a[i * words] = c;
      memcpy(&a[i * words + words - 26], &d, sizeof(d));
      expect(d, c);
    }
    auto &b = buffers.emplace_back(BufferAllocation{a.data(), a.size() * 4});
    MTLD3D12Resource r;
    r.buffer = &b;
    list.ExecuteIndirectExpanded(&sig, n, &r, 0, nullptr, 0);
  }

  void
  build() {
    // The most samplers a root signature takes fill the heap's blocks quickly.
    static MTLD3D12RootSignature root;
    root.NumStaticSamplers = of(4) ? 1 : 2032;
    if (!of(4))
      list.allocator.AllocateGPUHeap(kGPUHeapBlockSize - of(2 * kDrawHeapBytes) - 64, 16);
    list.rootsig_compute_ = &root;
    list.dirty_state_.set(DirtyState::ComputeRootArguments, DirtyState::ComputeRootSignature);
    for (uint32_t i = 0, n = 2 + of(80); i < n; ++i)
      switch (of(10)) {
      case 0:
        object = 1 + of(2);
        list.SetPipelineState1(object == 1 ? &several : &single);
        break;
      case 1:
        list.Constant(constant = of(1 << 16));
        break;
      case 2: { // a dispatch that writes a table
        list.SetPipelineState(&writer);
        object = 0;
        list.Dispatch(1, 1, 1);
        plain.push_back([c = constant](std::vector<Event> &) { write_table(c); });
        break;
      }
      case 3:
        list.Copy(i * 977 + 5);
        plain.push_back([c = i * 977 + 5](std::vector<Event> &) { write_table(c); });
        break;
      case 4:
        list.Barrier();
        break;
      case 5:
        if (object)
          indirect();
        break;
      default:
        for (uint32_t k = object ? 1 + (of(5) ? 0 : of(9)) : 0; k; --k) {
          auto d = desc();
          list.DispatchRays(&d);
          expect(d, constant);
        }
      }
    CHECK(list.cmdlist_valid_);
  }
};

int
main() {
  for (uint32_t i = 0; i < 8; ++i) {
    pipelines[i].pso = i;
    pipelines[i].threadgroup_size = {16, 4, 1};
  }
  writer.pso = kWriter;
  writer.threadgroup_size = {1, 1, 1};
  MTLD3D12Device device;
  StateObject several, single;
  auto make = [&](StateObject &o, std::vector<uint8_t> ids) {
    DXRParts p;
    for (auto id : ids) {
      p.libraries.push_back(device.kernels.library(&id, 1));
      p.shaders.push_back({uint32_t(p.libraries.size() - 1), id, id});
    }
    if (ids.size() == 1)
      o.variant.only = device.kernels.kernel(p, 0, "", 0);
    else
      for (auto id : ids)
        o.variant.each[id] = device.kernels.kernel(p, id, "", 0);
    if (o.variant.only) {
      CHECK(device.kernels.build(o.variant.only));
      o.variant.pipeline = &pipelines[ids[0]];
    }
  };
  make(several, {1, 2, 3});
  make(single, {4});

  uint32_t launches = 0, buffers = 0, lost = 0;
  for (uint32_t seed = 0; seed < 3000; ++seed) {
    Program p(seed, &device, several, single);
    p.build();
    uint32_t start[8][8];
    for (uint32_t i = 0; i < 8; ++i)
      tables[i][0] = i % 5;
    memcpy(start, tables, sizeof(tables));
    std::vector<Event> expected;
    for (auto &c : p.plain)
      c(expected);
    for (int again = 0; again < 2; ++again) {
      memcpy(tables, start, sizeof(tables));
      ran.clear();
      handed = 0;
      MTLD3D12CommandQueueImpl queue(&device);
      queue.Execute({p.list.allocator.first});
      queue.Finish();
      CHECK(ran == expected && !gaveUp);
      launches += ran.size();
      buffers += handed;
    }
    for (auto *f : p.list.allocator.foreign)
      CHECK(!*f);
  }
  // Two queues, and the second begins in the middle of the first one's call. The
  // same list on both: each runs as a whole.
  auto second = [](MTLD3D12Device &d, MTLD3D12CommandQueueImpl &queue, EncoderData *list, std::thread &thread, bool mayWait) {
    return [&d, &queue, list, &thread, mayWait] {
      auto done = std::make_shared<std::atomic<bool>>(false);
      thread = std::thread([&queue, list, done] {
        queue.Execute({list});
        *done = true;
      });
      while (!*done && !d.hand_over.waiting)
        std::this_thread::yield();
      CHECK(mayWait || *done);
    };
  };
  unsigned together = 0;
  for (uint32_t seed = 0; seed < 1000; ++seed) {
    Program p(seed, &device, several, single);
    p.build();
    for (uint32_t i = 0; i < 8; ++i)
      tables[i][0] = i % 5;
    uint32_t start[8][8];
    memcpy(start, tables, sizeof(tables));
    std::vector<Event> expected;
    for (int twice = 0; twice < 2; ++twice)
      for (auto &c : p.plain)
        c(expected);
    memcpy(tables, start, sizeof(tables));
    ran.clear();
    MTLD3D12CommandQueueImpl one(&device), two(&device);
    std::thread thread;
    whileWaiting = second(device, two, p.list.allocator.first, thread, true);
    one.Execute({p.list.allocator.first});
    together += !whileWaiting;
    meanwhile(whileWaiting);
    thread.join();
    one.Finish();
    two.Finish();
    CHECK(ran == expected);
  }
  CHECK(together > 300);
  // While a kernel is made the second queue goes on, here with copies that
  // write the tables. No launch may meet a record that is not its kernel's.
  unsigned built = 0;
  for (uint32_t seed = 0; seed < 500; ++seed) {
    MTLD3D12Device fresh;
    StateObject object;
    DXRParts parts;
    for (uint8_t id : {1, 2, 3}) {
      parts.libraries.push_back(fresh.kernels.library(&id, 1));
      parts.shaders.push_back({uint32_t(parts.libraries.size() - 1), id, id});
    }
    for (uint32_t id : {1, 2, 3})
      object.variant.each[id] = fresh.kernels.kernel(parts, id, "", 0);
    Program p(seed, &fresh, object, single);
    p.build();
    List copies(&fresh);
    for (uint32_t i = 0; i < 8; ++i) {
      tables[i][0] = i % 5;
      copies.Copy(i | p.of(7) << 3);
    }
    MTLD3D12CommandQueueImpl one(&fresh), two(&fresh);
    std::thread thread;
    whileBuilding = [&, copy = second(fresh, two, copies.allocator.first, thread, false)] {
      copy();
      // And the arguments of indirect launches are written for the next picture.
      for (auto &a : p.arguments)
        for (size_t words = a.size() % 28 ? 26 : 28, i = words - 4; i < a.size(); i += words)
          a[i] = 1 + p.of(900); // a command ends with the desc, width is its fourth last word
    };
    one.Execute({p.list.allocator.first});
    built += !whileBuilding;
    meanwhile(whileBuilding);
    thread.join();
    one.Finish();
    two.Finish();
    for (auto *f : p.list.allocator.foreign)
      CHECK(!*f);
  }
  CHECK(built > 100);
  // The GPU is lost behind an answer: nothing is launched on its word.
  unsigned errors = 0;
  for (uint32_t seed = 0; seed < 500; ++seed) {
    Program p(seed, &device, several, single);
    p.build();
    for (uint32_t i = 0; i < 8; ++i)
      tables[i][0] = i % 5;
    ran.clear();
    failing = 1;
    MTLD3D12CommandQueueImpl queue(&device);
    queue.Execute({p.list.allocator.first});
    if (handed > 0 && gaveUp) {
      ++errors;
      CHECK(gaveUp == 1);
      for (auto &e : ran)
        CHECK(e.kernel == 4); // the object with one shader asks nothing
    }
    queue.Finish();
    failing = gaveUp = afterwards = 0;
  }
  CHECK(errors > 300);
  // A kernel that cannot be made: the device is given up, and what ran is right.
  MTLD3D12Device broken;
  broken.failing = 2;
  std::swap(several.variant.each, several.variant.each);
  several.variant.each.clear();
  {
    DXRParts p;
    for (uint8_t id : {1, 2, 3}) {
      p.libraries.push_back(broken.kernels.library(&id, 1));
      p.shaders.push_back({uint32_t(p.libraries.size() - 1), id, id});
    }
    for (uint32_t id : {1, 2, 3})
      several.variant.each[id] = broken.kernels.kernel(p, id, "", 0);
  }
  for (uint32_t seed = 0; seed < 500; ++seed) {
    Program p(seed, &broken, several, single);
    p.build();
    for (uint32_t i = 0; i < 8; ++i)
      tables[i][0] = i % 5;
    ran.clear();
    gaveUp = afterwards = 0;
    // Three lists in one call. Nothing more is encoded once the device is given
    // up: one command buffer is open then, and it is said once.
    MTLD3D12CommandQueueImpl queue(&broken);
    queue.Execute({p.list.allocator.first, p.list.allocator.first, p.list.allocator.first});
    queue.Finish();
    CHECK(gaveUp <= 1 && afterwards == gaveUp);
    lost += gaveUp;
    for (auto &e : ran)
      CHECK(e.kernel != 2);
  }
  CHECK(lost > 100);
  several.variant.each.clear();
  printf("Ray lists: %s, %u launches in %u command buffers, %u and %u beside another queue, %u lists given up\n",
         failed ? "FAILED" : "passed", launches, buffers, together, built, lost);
  return failed != 0;
}
