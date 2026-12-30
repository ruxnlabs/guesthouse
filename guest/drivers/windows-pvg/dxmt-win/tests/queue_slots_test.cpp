// SPDX-License-Identifier: MIT
// A queue has 32 places for command buffers under way, and a thread that clears
// them in order. Several threads hand over work at once here, one of them many
// command buffers in one call, as ray tracing does. No place may be taken before
// it is clear. DXMT's own code, cut out by ray-launch.py, which also builds it
// with the thread sanitizer.
#include <array>
#include <atomic>
#include <cstdint>
#include <cstdio>
#include <memory>
#include <mutex>
#include <shared_mutex>
#include <thread>
#include <vector>

static std::atomic<int> failed;
#define CHECK(x) ((x) ? (void)0 : (void)(failed++ < 5 && printf("FAIL line %d: %s\n", __LINE__, #x)))
#define ERR(...) ((void)0)
#define SetThreadPriority(...) ((void)0)
#define ReleaseSemaphore(...) ((void)0)
typedef void *HANDLE;

namespace env {
inline void setThreadName(const char *) {}
}
enum { WMTCommandBufferStatusNotEnqueued, WMTCommandBufferStatusScheduled = 2, WMTCommandBufferStatusCompleted = 4,
       WMTCommandBufferStatusError = 5 };

namespace WMT {
struct Object {};
struct Buffer {};
struct Work {
  std::atomic<bool> committed = false, done = false;
};
static std::atomic<unsigned> underWay, most;
template <typename T> struct Reference : T {
  using T::T;
  Reference() = default;
  Reference(const T &t) : T(t) {}
};
struct CommandBuffer {
  std::shared_ptr<Work> work;
  int status() const { return work && work->done ? WMTCommandBufferStatusCompleted : WMTCommandBufferStatusScheduled; }
  void
  waitUntilCompleted() {
    CHECK(work && work->committed);
    static std::atomic<unsigned> n;
    if (n++ % 8 == 0)
      std::this_thread::sleep_for(std::chrono::microseconds(50));
    if (work)
      work->done = true;
  }
  void
  commit() {
    CHECK(work && !work->committed);
    unsigned now = ++underWay, old = most;
    while (old < now && !most.compare_exchange_weak(old, now))
      ;
    work->committed = true;
  }
};
// A place: whoever fills it must find it empty.
template <> struct Reference<CommandBuffer> : CommandBuffer {
  Reference() = default;
  Reference(const CommandBuffer &c) : CommandBuffer(c) {}
  Reference &
  operator=(const CommandBuffer &c) {
    CHECK(!work);
    work = c.work;
    return *this;
  }
  Reference(const Reference &) = default;
  Reference &
  operator=(const Reference &o) {
    if (!o.work && work)
      --underWay;
    else
      CHECK(!work || !o.work);
    work = o.work;
    return *this;
  }
};
struct CommandQueue {
  CommandBuffer commandBuffer() { return {std::make_shared<Work>()}; }
};
inline Object MakeAutoreleasePool() { return {}; }
} // namespace WMT

namespace dxmt {
using mutex = std::mutex;
using shared_mutex = std::shared_mutex;
struct MTLD3D12Device {
  shared_mutex hand_over;
  shared_mutex &GetHandOverMutex() { return hand_over; }
};
constexpr auto kCommandQueueSize = 32u;

class MTLD3D12CommandQueueImpl {
public:
  MTLD3D12Device device, *device_ = &device;
  WMT::CommandQueue queue_;
  std::atomic_uint64_t inflight_cmdbuf_seq_ = 1, inflight_cmdbuf_count_ = 0, inflight_cmdbuf_stop_ = 0;
  struct InflightCommandBuffer {
    WMT::Reference<WMT::CommandBuffer> cmdbuf{};
    std::vector<WMT::Reference<WMT::Buffer>> visibility_buffers;
    HANDLE semaphore{};
  };
  std::array<InflightCommandBuffer, kCommandQueueSize> inflight_cmdbuf_pool_;
  dxmt::mutex mutex_commit_;

#include "queue-thread.inc"
#include "ray-queue.inc"

  std::thread waiting{[this] { CommandBufferWaitingThread(); }};
  ~MTLD3D12CommandQueueImpl() {
    std::lock_guard<dxmt::mutex> lock(mutex_commit_);
    inflight_cmdbuf_stop_.store(inflight_cmdbuf_seq_.fetch_add(1));
    inflight_cmdbuf_seq_.notify_one();
    waiting.join();
  }
};
} // namespace dxmt

int
main() {
  constexpr unsigned kThreads = 5, kCalls = 1500;
  uint64_t handed = 0, expected = 0;
  {
    dxmt::MTLD3D12CommandQueueImpl queue;
    std::vector<std::thread> threads;
    for (unsigned t = 0; t < kThreads; ++t)
      threads.emplace_back([&queue, t] {
        for (unsigned i = 0; i < kCalls; ++i) {
          auto scope = queue.StartCommitting();
          for (unsigned k = t ? 0 : i % 5; k; --k)
            scope.Turn();
        }
      });
    for (auto &t : threads)
      t.join();
    handed = queue.inflight_cmdbuf_seq_ - 1;
  }
  for (unsigned i = 0; i < kCalls; ++i)
    expected += i % 5;
  expected += kThreads * kCalls;
  CHECK(handed == expected);
  CHECK(WMT::most <= dxmt::kCommandQueueSize);
  CHECK(WMT::most > dxmt::kCommandQueueSize / 2);
  printf("Queue slots: %s, %llu command buffers, at most %u of 32 at once\n", failed ? "FAILED" : "passed",
         (unsigned long long)handed, WMT::most.load());
  return failed != 0;
}
