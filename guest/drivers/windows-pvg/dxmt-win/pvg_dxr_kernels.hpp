// SPDX-License-Identifier: MIT
// Ray tracing kernels, one for each ray generation shader with only what that
// one can start. State objects that need the same kernel share it, also when a
// program adds shaders to an object. No Windows and no Metal in here, for
// tests/dxr_kernels_test.cpp.
#pragma once
#include "pvg_dxr_pipeline.h"
#include <algorithm>
#include <atomic>
#include <condition_variable>
#include <cstdio>
#include <cstring>
#include <deque>
#include <functional>
#include <memory>
#include <mutex>
#include <set>
#include <string>
#include <unordered_map>
#include <utility>
#include <vector>
#ifdef _WIN32
#include <windows.h>
#else
#include <pthread.h>
#include <sys/types.h>
extern "C" pid_t getpid(void);
#endif

namespace dxmt {

// A DXIL library and what its shaders are. Equal bytes are one object, so that
// comparing two libraries is comparing two pointers.
struct DXRLibrary {
  std::vector<uint8_t> bytes;
  std::vector<pvg_dxr_facts> shaders; // in the order of their selectors

  void
  sort() {
    std::sort(shaders.begin(), shaders.end(),
              [](const pvg_dxr_facts &a, const pvg_dxr_facts &b) { return a.selector < b.selector; });
  }
};

// What a kernel is made of.
struct DXRParts {
  uint32_t depth = 0, flags = 0;
  std::vector<pvg_dxr_export> shaders;
  std::vector<pvg_dxr_binding> bindings;
  std::vector<std::shared_ptr<const DXRLibrary>> libraries;

  const pvg_dxr_facts *
  facts(const pvg_dxr_export &e) const {
    if (e.library >= libraries.size())
      return nullptr;
    auto &known = libraries[e.library]->shaders;
    auto f = std::lower_bound(known.begin(), known.end(), e.source,
                              [](const pvg_dxr_facts &a, uint32_t b) { return a.selector < b; });
    return f != known.end() && f->selector == e.source ? &*f : nullptr;
  }

  // The ray generation shader named and all it can start: whatever kind of
  // shader a ray may run, the program's tables decide which one of them.
  // only = 0: every shader. False: one is not in its library.
  bool
  reduce(uint32_t only, DXRParts &out) const {
    uint32_t kinds = 0, before = ~0u;
    bool found = !only;
    for (auto &e : shaders) {
      auto *f = facts(e);
      if (!f)
        return false;
      if (e.selector == only && f->stage == PVG_DXR_RAYGEN) {
        kinds = f->runs;
        found = true;
      }
    }
    if (!found)
      return false;
    while (kinds != before) {
      before = kinds;
      for (auto &e : shaders)
        if (auto *f = facts(e); f->stage != PVG_DXR_RAYGEN && kinds & PVG_DXR_KIND(f->stage))
          kinds |= f->runs;
    }
    out = {};
    out.depth = depth;
    out.flags = flags;
    out.libraries = libraries;
    for (auto &e : shaders) {
      auto *f = facts(e);
      if (!only || (f->stage == PVG_DXR_RAYGEN ? e.selector == only : kinds & PVG_DXR_KIND(f->stage)))
        out.shaders.push_back(e);
    }
    std::set<uint32_t> kept{0};
    for (auto &e : out.shaders)
      kept.insert(e.selector);
    for (auto &b : bindings)
      if (kept.count(b.selector))
        out.bindings.push_back(b);
    out.order();
    return true;
  }

  // Programs name the same shaders in another order each time. One order for
  // all, or no kernel would be found again. What binds one shader's registers
  // stays as it was: airconv takes the first that fits.
  void
  order() {
    auto less = [](const auto &a, const auto &b) { return a.selector < b.selector; };
    std::stable_sort(shaders.begin(), shaders.end(), less);
    std::stable_sort(bindings.begin(), bindings.end(), less);
    std::vector<uint32_t> place(libraries.size(), UINT32_MAX);
    std::vector<std::shared_ptr<const DXRLibrary>> ordered;
    for (auto &e : shaders) {
      auto &at = place[e.library];
      if (at == UINT32_MAX) {
        at = uint32_t(ordered.size());
        ordered.push_back(libraries[e.library]);
      }
      e.library = at;
    }
    libraries = std::move(ordered);
  }

  // What airconv reads. only: 0 for a kernel of all these shaders.
  std::vector<uint8_t>
  input(uint32_t only) const {
    std::vector<uint8_t> bytes;
    auto append = [&](const void *p, size_t size) {
      auto *start = static_cast<const uint8_t *>(p);
      if (size)
        bytes.insert(bytes.end(), start, start + size);
    };
    pvg_dxr_pipeline header{PVG_DXR_LIBRARY, PVG_DXR_VERSION, depth, flags, uint32_t(libraries.size()),
                            uint32_t(shaders.size()), uint32_t(bindings.size()), only};
    size_t size = sizeof(header) + shaders.size() * sizeof(pvg_dxr_export) + bindings.size() * sizeof(pvg_dxr_binding);
    for (auto &l : libraries)
      size += 4 + l->bytes.size();
    bytes.reserve(size);
    append(&header, sizeof(header));
    append(shaders.data(), shaders.size() * sizeof(pvg_dxr_export));
    append(bindings.data(), bindings.size() * sizeof(pvg_dxr_binding));
    for (auto &l : libraries) {
      auto n = uint32_t(l->bytes.size());
      append(&n, 4);
      append(l->bytes.data(), n);
    }
    return bytes;
  }

  bool
  operator==(const DXRParts &o) const {
    auto same = [](const auto &a, const auto &b) {
      return a.size() == b.size() && (a.empty() || !memcmp(a.data(), b.data(), a.size() * sizeof(a[0])));
    };
    return depth == o.depth && flags == o.flags && libraries == o.libraries && same(shaders, o.shaders) &&
           same(bindings, o.bindings);
  }
};

inline uint64_t
DXRHash(const void *data, size_t size, uint64_t h = 0xcbf29ce484222325ull) {
  auto *p = static_cast<const uint8_t *>(data);
  uint64_t word;
  for (; size >= 8; p += 8, size -= 8) {
    memcpy(&word, p, 8);
    h = (h ^ word) * 0x9e3779b97f4a7c15ull;
    h ^= h >> 32;
  }
  while (size--)
    h = (h ^ *p++) * 0x100000001b3ull;
  return h;
}

// Objects found by what they are made of, for as long as somebody has them.
template <typename T> class DXRShared {
  std::mutex lock_;
  std::unordered_multimap<uint64_t, std::weak_ptr<T>> known_;
  size_t sweep_ = 64;

  template <typename Same>
  std::shared_ptr<T>
  find(uint64_t hash, Same &&same) {
    auto [i, end] = known_.equal_range(hash);
    for (; i != end; ++i)
      if (auto found = i->second.lock(); found && same(*found))
        return found;
    return nullptr;
  }

public:
  // make() runs without the lock. If two threads make the same, one wins.
  template <typename Same, typename Make>
  std::shared_ptr<T>
  get(uint64_t hash, Same &&same, Make &&make) {
    {
      std::lock_guard guard(lock_);
      if (auto found = find(hash, same))
        return found;
    }
    std::shared_ptr<T> made = make();
    if (!made)
      return nullptr;
    std::lock_guard guard(lock_);
    if (auto found = find(hash, same))
      return found;
    if (known_.size() >= sweep_) {
      for (auto i = known_.begin(); i != known_.end();)
        i = i->second.expired() ? known_.erase(i) : std::next(i);
      sweep_ = 2 * known_.size() + 64;
    }
    known_.emplace(hash, made);
    return made;
  }
};

template <typename Pipeline> class DXRKernels;

template <typename Pipeline> struct DXRKernel {
  DXRParts parts;
  uint32_t only = 0;
  std::vector<uint8_t> root; // the global root signature
  Pipeline pipeline{};       // to be read once build() said yes
  size_t size = 0;           // of its code, from whoever builds it

  std::mutex lock;
  std::condition_variable changed;
  enum { New, Building, Ready, Failed } state = New;
  unsigned users = 0;
  uint64_t idle = 0; // since when nobody uses it and the table keeps it, or 0
  DXRKernels<Pipeline> *table = nullptr;
  bool queued = false;
  std::atomic<bool> launched = false;
};

// Somebody who needs a kernel. The last one waits for a thread that still
// builds it, as building needs the device, and leaves a finished one to the
// table. He must be gone before the table is.
template <typename Pipeline> class DXRKernelUse {
  std::shared_ptr<DXRKernel<Pipeline>> k_;

public:
  DXRKernelUse() = default;
  explicit DXRKernelUse(std::shared_ptr<DXRKernel<Pipeline>> k) : k_(std::move(k)) {
    if (k_) {
      Pipeline lost{}; // goes without the lock
      std::lock_guard guard(k_->lock);
      if (!k_->users++ && k_->idle)
        lost = k_->table->taken(*k_);
    }
  }
  DXRKernelUse(const DXRKernelUse &o) : DXRKernelUse(o.k_) {}
  DXRKernelUse(DXRKernelUse &&o) noexcept : k_(std::move(o.k_)) {}
  DXRKernelUse &
  operator=(DXRKernelUse o) noexcept {
    k_.swap(o.k_);
    return *this;
  }
  ~DXRKernelUse() {
    if (!k_)
      return;
    std::unique_lock guard(k_->lock);
    if (--k_->users)
      return;
    k_->changed.wait(guard, [&] { return k_->state != DXRKernel<Pipeline>::Building; });
    if (k_->users || k_->idle)
      return; // somebody new came while this one waited, and may have gone again
    k_->table->left(k_, guard);
  }
  explicit operator bool() const { return bool(k_); }
  DXRKernel<Pipeline> &operator*() const { return *k_; }
  DXRKernel<Pipeline> *operator->() const { return k_.get(); }
  bool operator==(const DXRKernelUse &o) const { return k_ == o.k_; }
  bool operator!=(const DXRKernelUse &o) const { return k_ != o.k_; }
  const std::shared_ptr<DXRKernel<Pipeline>> &shared() const { return k_; }
};

template <typename Pipeline> class DXRKernels {
public:
  using Kernel = DXRKernel<Pipeline>;
  using Use = DXRKernelUse<Pipeline>;
  // Fills in the pipeline, false if there is none. May run on several threads.
  using Builder = std::function<bool(Kernel &)>;
  // The facts of a library, false if it is none.
  using Reader = std::function<bool(DXRLibrary &)>;
  // Whether the GPU is lost, and with it every pipeline.
  using Lost = std::function<bool()>;

  // Programs throw their state objects away and ask for the same ones again. So
  // the table keeps the last finished kernels nobody uses, at most idle of them
  // with that many bytes of code. On the Mac they may take several times that.
  // A Pipeline must not hold the device, or the device would never end.
  DXRKernels(Builder build, Reader read, Lost lost, unsigned threads = 4, size_t idle = 128, size_t bytes = 64u << 20)
      : build_(std::move(build)), read_(std::move(read)), lost_(std::move(lost)), most_(threads), most_idle_(idle),
        most_bytes_(bytes) {}

  // Nobody uses a kernel any more.
  ~DXRKernels() {
    {
      std::lock_guard guard(lock_);
      stop_ = true;
      waiting_.clear();
    }
    wake_.notify_all();
    for (auto t : threads_)
      join(t);
  }

  std::shared_ptr<const DXRLibrary>
  library(const void *data, size_t size) {
    auto same = [&](const DXRLibrary &l) { return l.bytes.size() == size && !memcmp(l.bytes.data(), data, size); };
    return libraries_.get(DXRHash(data, size), same, [&]() -> std::shared_ptr<const DXRLibrary> {
      auto l = std::make_shared<DXRLibrary>();
      auto *p = static_cast<const uint8_t *>(data);
      l->bytes.assign(p, p + size);
      if (!read_(*l))
        return nullptr;
      l->sort();
      return l;
    });
  }

  // The kernel for one ray generation shader of all, or with only = 0 for all.
  // It is not built yet. Null: a shader is missing.
  Use
  kernel(const DXRParts &all, uint32_t only, const void *root, size_t rootSize) {
    DXRParts parts;
    if (!all.reduce(only, parts))
      return {};
    auto hash = DXRHash(root, rootSize, only + 1);
    hash = DXRHash(parts.shaders.data(), parts.shaders.size() * sizeof(pvg_dxr_export), hash);
    hash = DXRHash(parts.bindings.data(), parts.bindings.size() * sizeof(pvg_dxr_binding), hash);
    for (auto &l : parts.libraries) {
      auto *p = l.get();
      hash = DXRHash(&p, sizeof(p), hash);
    }
    auto same = [&](const Kernel &k) {
      return k.only == only && k.parts == parts && k.root.size() == rootSize &&
             (!rootSize || !memcmp(k.root.data(), root, rootSize));
    };
    return Use(kernels_.get(hash, same, [&] {
      auto k = std::make_shared<Kernel>();
      k->parts = std::move(parts);
      k->only = only;
      k->table = this;
      auto *p = static_cast<const uint8_t *>(root);
      if (rootSize)
        k->root.assign(p, p + rootSize);
      // same() looks at parts once more
      parts = k->parts;
      return k;
    }));
  }

  // Builds it, or waits for the thread that does. One that failed is tried
  // again: it may have been for want of memory.
  bool
  build(const Use &use) {
    auto &k = *use;
    {
      std::unique_lock guard(k.lock);
      k.changed.wait(guard, [&] { return k.state != Kernel::Building; });
      if (k.state == Kernel::Ready)
        return true;
      k.state = Kernel::Building;
    }
    return finish(k);
  }

  static bool
  ready(const Use &use) {
    std::lock_guard guard(use->lock);
    return use->state == Kernel::Ready;
  }

  // Has it built by a thread of ours, if nobody built it yet.
  void
  ahead(const Use &use) {
    {
      std::lock_guard guard(use->lock);
      if (use->state != Kernel::New || use->queued)
        return;
      use->queued = true;
    }
    std::lock_guard guard(lock_);
    waiting_.push_back(use.shared());
    if (threads_.size() < most_ && free_ < waiting_.size()) {
      thread_t t;
      if (start(t))
        threads_.push_back(t);
    }
    wake_.notify_one();
  }

  // A shader that was launched once will be again, also from the next object
  // that has it.
  void
  launched(Kernel &k) {
    if (k.launched.exchange(true))
      return;
    if (auto shader = generator(k.parts, k.only); shader.first) {
      uint64_t key = shaderKey(shader);
      bool need_save = false;
      {
        std::lock_guard guard(lock_);
        launched_.insert(std::move(shader));
        if (!remembered_path_.empty() && key && remembered_.insert(key).second) {
          remembered_order_.push_back(key);
          while (remembered_order_.size() > kMostRemembered) {
            remembered_.erase(remembered_order_.front());
            remembered_order_.pop_front();
          }
          ++remembered_gen_;
          need_save = true;
        }
      }
      if (need_save)
        saveRemembered();
    }
  }

  bool
  wasLaunched(const DXRParts &parts, uint32_t only) {
    auto shader = generator(parts, only);
    std::lock_guard guard(lock_);
    return shader.first && launched_.count(shader);
  }

  // Loads the bounded set of ray generation shaders launched in earlier runs
  // of this program so warm starts can prewarm only those on worker threads.
  void
  loadRemembered(std::string path) {
    std::lock_guard save_guard(save_lock_);
    std::vector<uint64_t> keys;
    if (!path.empty()) {
      if (FILE *f = std::fopen(path.c_str(), "rb")) {
        RememberedHeader hdr{};
        if (std::fread(&hdr, sizeof(hdr), 1, f) == 1 && hdr.magic == kRememberedMagic &&
            hdr.version == kRememberedVersion && hdr.count <= kMostRemembered) {
          keys.resize(hdr.count);
          if (hdr.count && std::fread(keys.data(), sizeof(uint64_t), hdr.count, f) != hdr.count)
            keys.clear();
        }
        std::fclose(f);
      }
    }
    std::lock_guard guard(lock_);
    remembered_path_ = std::move(path);
    remembered_.clear();
    remembered_order_.clear();
    for (uint64_t k : keys) {
      if (k && remembered_.insert(k).second)
        remembered_order_.push_back(k);
    }
    saved_gen_ = ++remembered_gen_;
  }

  // Schedules background builds (ahead) for kernels whose ray generation
  // shader was launched in an earlier run of this program. Non-blocking;
  // build failures remain deferred until an actual launch.
  void
  prewarmRemembered(const std::vector<Use> &all) {
    std::vector<const Use *> warm;
    {
      std::lock_guard guard(lock_);
      if (remembered_.empty())
        return;
      for (auto &use : all) {
        auto shader = generator(use->parts, use->only);
        if (!shader.first || launched_.count(shader))
          continue;
        if (remembered_.count(shaderKey(shader)))
          warm.push_back(&use);
      }
    }
    for (auto *use : warm)
      ahead(*use);
  }

  // Those among a new object's kernels whose shader was launched before, on this
  // thread and ours together. The program waits now, not in a picture. False:
  // one cannot be made.
  bool
  buildLaunched(const std::vector<Use> &all) {
    std::vector<const Use *> known;
    for (auto &use : all)
      if (wasLaunched(use->parts, use->only))
        known.push_back(&use);
    for (size_t i = 1; i < known.size(); ++i)
      ahead(*known[i]);
    bool ok = true;
    for (auto *use : known)
      ok = build(*use) && ok;
    return ok;
  }

private:
  friend Use;

  // Under the kernel's lock: somebody uses it again. What it returns goes with
  // the GPU that is lost.
  Pipeline
  taken(Kernel &k) {
    {
      std::lock_guard guard(idle_lock_);
      auto i = std::find_if(idle_.begin(), idle_.end(), [&](auto &e) { return e.first == k.idle; });
      if (i != idle_.end()) {
        idle_.erase(i);
        idle_bytes_ -= k.size;
      }
    }
    k.idle = 0;
    return lost_() ? forget(k) : Pipeline{};
  }

  // Nobody uses a kernel any more. Its lock is let go here.
  void
  left(const std::shared_ptr<Kernel> &k, std::unique_lock<std::mutex> &guard) {
    std::vector<Pipeline> last;
    std::deque<std::pair<uint64_t, std::shared_ptr<Kernel>>> over;
    if (k->state != Kernel::Ready || !most_idle_ || lost_()) {
      last.push_back(forget(*k));
    } else {
      std::lock_guard mine(idle_lock_);
      k->idle = ++clock_;
      idle_.emplace_back(k->idle, k);
      idle_bytes_ += k->size;
      for (; idle_.size() > most_idle_ || idle_bytes_ > most_bytes_; idle_.pop_front()) {
        idle_bytes_ -= idle_.front().second->size;
        over.push_back(std::move(idle_.front()));
      }
    }
    guard.unlock();
    for (auto &[since, old] : over) {
      std::lock_guard its(old->lock);
      if (old->idle != since)
        continue; // somebody took it just now
      old->idle = 0;
      last.push_back(forget(*old));
    }
  }

  static Pipeline
  forget(Kernel &k) {
    Pipeline last{};
    std::swap(last, k.pipeline);
    k.state = Kernel::New;
    return last;
  }

  using Shader = std::pair<std::shared_ptr<const DXRLibrary>, uint32_t>;
#ifdef _WIN32
  using thread_t = HANDLE;
#else
  using thread_t = pthread_t;
#endif

  static Shader
  generator(const DXRParts &parts, uint32_t only) {
    for (auto &e : parts.shaders)
      if (auto *f = parts.facts(e); f && f->stage == PVG_DXR_RAYGEN && (!only || e.selector == only))
        return {parts.libraries[e.library], e.source};
    return {};
  }

  static constexpr uint32_t kRememberedMagic = 0x4C525844u; // "DXRL"
  static constexpr uint32_t kRememberedVersion = 1u;
  static constexpr size_t kMostRemembered = 1024;
  struct RememberedHeader {
    uint32_t magic;
    uint32_t version;
    uint32_t count;
    uint32_t reserved;
  };

  static uint64_t
  shaderKey(const Shader &shader) {
    if (!shader.first)
      return 0;
    uint64_t h = DXRHash(shader.first->bytes.data(), shader.first->bytes.size());
    return DXRHash(&shader.second, sizeof(shader.second), h);
  }

  static unsigned long
  processId() {
#ifdef _WIN32
    return static_cast<unsigned long>(GetCurrentProcessId());
#else
    return static_cast<unsigned long>(::getpid());
#endif
  }

  // Serialized via save_lock_ (always acquired outside lock_) so concurrent
  // threads neither collide on a shared .tmp path nor overwrite a newer
  // snapshot with an older one. Unique per-(pid, seq) temp names also avoid
  // collisions across separate instances or processes.
  void
  saveRemembered() {
    std::lock_guard save_guard(save_lock_);
    std::string path;
    std::vector<uint64_t> keys;
    uint64_t gen = 0;
    {
      std::lock_guard guard(lock_);
      if (remembered_path_.empty() || saved_gen_ >= remembered_gen_)
        return;
      path = remembered_path_;
      gen = remembered_gen_;
      keys.assign(remembered_order_.begin(), remembered_order_.end());
    }
    static std::atomic<uint64_t> tmp_seq{0};
    uint64_t seq = ++tmp_seq;
    std::string tmp = path + "." + std::to_string(processId()) + "." + std::to_string(seq) + ".tmp";
    FILE *f = std::fopen(tmp.c_str(), "wb");
    if (!f)
      return;
    RememberedHeader hdr{kRememberedMagic, kRememberedVersion, uint32_t(keys.size()), 0};
    bool ok = std::fwrite(&hdr, sizeof(hdr), 1, f) == 1 &&
              (keys.empty() || std::fwrite(keys.data(), sizeof(uint64_t), keys.size(), f) == keys.size());
    ok = std::fclose(f) == 0 && ok;
    if (!ok) {
      std::remove(tmp.c_str());
      return;
    }
#ifdef _WIN32
    bool moved = MoveFileExA(tmp.c_str(), path.c_str(), MOVEFILE_REPLACE_EXISTING) != 0;
    if (!moved)
      DeleteFileA(tmp.c_str());
#else
    bool moved = std::rename(tmp.c_str(), path.c_str()) == 0;
    if (!moved)
      std::remove(tmp.c_str());
#endif
    if (moved) {
      std::lock_guard guard(lock_);
      if (saved_gen_ < gen)
        saved_gen_ = gen;
    }
  }

  // Whoever set it to Building.
  bool
  finish(Kernel &k) {
    bool ok = false;
    try {
      ok = build_(k);
    } catch (const std::bad_alloc &) {
    }
    std::lock_guard guard(k.lock);
    k.state = ok ? Kernel::Ready : Kernel::Failed;
    k.changed.notify_all();
    return ok;
  }

  void
  work() {
    std::unique_lock guard(lock_);
    for (;;) {
      ++free_;
      wake_.wait(guard, [&] { return stop_ || !waiting_.empty(); });
      --free_;
      if (stop_)
        return;
      auto k = waiting_.front().lock();
      waiting_.pop_front();
      guard.unlock();
      if (k) {
        bool take;
        {
          std::lock_guard mine(k->lock);
          k->queued = false;
          take = k->users && k->state == Kernel::New;
          if (take)
            k->state = Kernel::Building;
        }
        if (take)
          finish(*k);
        k.reset(); // without a pipeline, if this was the last one
      }
      guard.lock();
    }
  }

  // The converter is recursive: more stack than a program's threads may have.
  static constexpr size_t StackBytes = 16u << 20;
#ifdef _WIN32
  static DWORD WINAPI
  entry(void *self) {
    SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    static_cast<DXRKernels *>(self)->work();
    return 0;
  }
  bool
  start(thread_t &t) {
    return (t = CreateThread(nullptr, StackBytes, entry, this, STACK_SIZE_PARAM_IS_A_RESERVATION, nullptr));
  }
  static void
  join(thread_t t) {
    WaitForSingleObject(t, INFINITE);
    CloseHandle(t);
  }
#else
  static void *
  entry(void *self) {
    static_cast<DXRKernels *>(self)->work();
    return nullptr;
  }
  bool
  start(thread_t &t) {
    pthread_attr_t attr;
    pthread_attr_init(&attr);
    pthread_attr_setstacksize(&attr, StackBytes);
    bool ok = !pthread_create(&t, &attr, entry, this);
    pthread_attr_destroy(&attr);
    return ok;
  }
  static void
  join(thread_t t) {
    pthread_join(t, nullptr);
  }
#endif

  Builder build_;
  Reader read_;
  Lost lost_;
  DXRShared<const DXRLibrary> libraries_;
  DXRShared<Kernel> kernels_;
  std::mutex save_lock_; // acquired outside lock_ for serialized disk writes
  std::mutex lock_; // the rest
  std::condition_variable wake_;
  std::deque<std::weak_ptr<Kernel>> waiting_;
  std::set<Shader> launched_;
  std::string remembered_path_;
  std::set<uint64_t> remembered_;
  std::deque<uint64_t> remembered_order_;
  uint64_t remembered_gen_ = 0;
  uint64_t saved_gen_ = 0;
  std::vector<thread_t> threads_;
  size_t free_ = 0;
  unsigned most_;
  bool stop_ = false;
  std::mutex idle_lock_; // taken last
  std::deque<std::pair<uint64_t, std::shared_ptr<Kernel>>> idle_; // the longest first
  uint64_t clock_ = 0;
  size_t idle_bytes_ = 0;
  size_t most_idle_, most_bytes_;
};

} // namespace dxmt
