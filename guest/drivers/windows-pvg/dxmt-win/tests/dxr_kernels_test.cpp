// SPDX-License-Identifier: MIT
// usage: dxr_kernels_test                      threads, failures, sharing
//        dxr_kernels_test IN FACTS SHADER OUT  what one shader's kernel is made of (raygen.py)
#include "../pvg_dxr_kernels.hpp"
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <dirent.h>
#include <fstream>
#include <iterator>
#include <sstream>
#include <atomic>
#include <string>
#include <sys/stat.h>
#include <thread>

using namespace dxmt;

// Counts who holds the device, as a pipeline does. It ends once, and not on a
// thread of the kernels' own.
static std::atomic<int> held;
static thread_local bool ours;
static std::atomic<int> misplaced;
struct Pipeline {
  int id = 0;
  Pipeline() = default;
  explicit Pipeline(int id) : id(id) { ++held; }
  Pipeline(Pipeline &&o) noexcept : id(std::exchange(o.id, 0)) {}
  Pipeline &
  operator=(Pipeline &&o) noexcept {
    std::swap(id, o.id);
    return *this;
  }
  ~Pipeline() {
    if (!id)
      return;
    --held;
    if (ours)
      ++misplaced;
  }
};
using Kernels = DXRKernels<Pipeline>;

static int failed;
#define CHECK(x) ((x) ? (void)0 : (void)(failed++, printf("FAIL line %d: %s\n", __LINE__, #x)))

enum : uint32_t {
  Any = PVG_DXR_KIND(PVG_DXR_ANY_HIT), Closest = PVG_DXR_KIND(PVG_DXR_CLOSEST_HIT), Missed = PVG_DXR_KIND(PVG_DXR_MISS),
  Call = PVG_DXR_KIND(PVG_DXR_CALLABLE)
};

static int
reduce(char **argv) {
  std::ifstream in(argv[1], std::ios::binary), facts(argv[2]);
  std::vector<uint8_t> all((std::istreambuf_iterator<char>(in)), {});
  pvg_dxr_pipeline h;
  size_t at = 0;
  auto read = [&](void *to, size_t size) {
    if (all.size() - at < size)
      exit(2);
    if (size)
      memcpy(to, &all[at], size);
    at += size;
  };
  read(&h, sizeof(h));
  DXRParts parts, one;
  parts.depth = h.depth;
  parts.flags = h.flags;
  parts.shaders.resize(h.exports);
  parts.bindings.resize(h.bindings);
  read(parts.shaders.data(), h.exports * sizeof(pvg_dxr_export));
  read(parts.bindings.data(), h.bindings * sizeof(pvg_dxr_binding));
  std::vector<pvg_dxr_facts> known;
  for (pvg_dxr_facts f; facts >> f.selector >> f.stage >> f.runs;)
    known.push_back(f);
  for (uint32_t i = 0, n; i < h.libraries; ++i) {
    read(&n, 4);
    auto l = std::make_shared<DXRLibrary>();
    l->bytes.resize(n);
    read(l->bytes.data(), n);
    l->shaders = known;
    l->sort();
    parts.libraries.push_back(l);
  }
  auto only = uint32_t(strtoul(argv[3], nullptr, 10));
  if (!parts.reduce(only, one))
    return 1;
  auto bytes = one.input(only);
  std::ofstream(argv[4], std::ios::binary).write(reinterpret_cast<char *>(bytes.data()), bytes.size());
  return 0;
}

static thread_local bool user;
static std::atomic<int> builds, reads, running, most;
static std::atomic<bool> failing, slow, gate, gpuLost;

static bool
lost() {
  return gpuLost;
}

static bool
build(Kernels::Kernel &k) {
  ours = !user;
  int now = ++running, old = most;
  while (old < now && !most.compare_exchange_weak(old, now))
    ;
  while (gate)
    std::this_thread::yield();
  if (slow)
    std::this_thread::sleep_for(std::chrono::milliseconds(2));
  ++builds;
  k.pipeline = Pipeline(int(k.only));
  k.size = 100;
  --running;
  if (failing.exchange(false))
    throw std::bad_alloc();
  return k.only != 666;
}

// Test libraries are lists of facts.
static bool
read(DXRLibrary &l) {
  ++reads;
  l.shaders.resize(l.bytes.size() / sizeof(pvg_dxr_facts));
  memcpy(l.shaders.data(), l.bytes.data(), l.bytes.size());
  return !l.shaders.empty() && l.shaders[0].stage;
}

struct Object {
  DXRParts parts;
  void
  add(Kernels &k, std::vector<pvg_dxr_facts> facts) {
    auto l = k.library(facts.data(), facts.size() * sizeof(facts[0]));
    parts.libraries.push_back(l);
    for (auto &f : facts)
      parts.shaders.push_back({uint32_t(parts.libraries.size() - 1), f.selector, f.selector});
  }
};

static Object
game(Kernels &k) {
  Object o;
  o.parts.depth = 1;
  o.add(k, {{1, PVG_DXR_RAYGEN, Any | Closest | Missed}});
  o.add(k, {{2, PVG_DXR_RAYGEN, Any | Missed}});
  o.add(k, {{3, PVG_DXR_RAYGEN, 0}});
  o.add(k, {{10, PVG_DXR_CLOSEST_HIT, Call}, {11, PVG_DXR_ANY_HIT, 0}});
  o.add(k, {{20, PVG_DXR_MISS, 0}});
  o.add(k, {{30, PVG_DXR_CALLABLE, 0}});
  o.parts.bindings = {{0, 0, 0, 1, 0, 4}, {1, 2, 0, 1, 0, 1}, {10, 1, 0, 1, 0, 1}};
  return o;
}

static void
sharing() {
  Kernels k(build, read, lost);
  const char root[] = "root", other[] = "tree";
  auto a = game(k), b = game(k);
  CHECK(reads == 6);
  uint32_t nothing[3] = {};
  CHECK(!k.library(nothing, sizeof(nothing)));
  auto one = k.kernel(a.parts, 1, root, 4), two = k.kernel(a.parts, 2, root, 4), three = k.kernel(a.parts, 3, root, 4);
  CHECK(one && two && three && one != two);
  CHECK(k.kernel(b.parts, 1, root, 4) == one);
  CHECK(k.kernel(a.parts, 1, other, 4) != one && k.kernel(a.parts, 1, root, 3) != one);
  CHECK(!k.kernel(a.parts, 10, root, 4) && !k.kernel(a.parts, 99, root, 4));
  CHECK(one->parts.shaders.size() == 5 && one->parts.libraries.size() == 4 && one->parts.bindings.size() == 3);
  CHECK(two->parts.shaders.size() == 3 && two->parts.libraries.size() == 3 && two->parts.bindings.size() == 1);
  CHECK(three->parts.shaders.size() == 1);
  CHECK(k.kernel(a.parts, 0, root, 4)->parts == a.parts);
  auto part = a.parts;
  part.shaders.erase(part.shaders.begin()); // its library goes, too
  auto rest = k.kernel(part, 0, root, 4);
  CHECK(rest->parts.shaders.size() == 6 && rest->parts.libraries.size() == 5 && rest->parts.bindings.size() == 2);
  part.shaders[0].source = 77;
  CHECK(!k.kernel(part, 0, root, 4));

  // One more material: only what can start closest-hit is another kernel.
  b.add(k, {{12, PVG_DXR_CLOSEST_HIT, 0}});
  CHECK(k.kernel(b.parts, 1, root, 4) != one);
  CHECK(k.kernel(b.parts, 2, root, 4) == two && k.kernel(b.parts, 3, root, 4) == three);
  // The same shaders, but one thing differs that no shader's code shows.
  auto differs = [&](auto change) {
    auto c = game(k);
    change(c.parts);
    return k.kernel(c.parts, 1, root, 4) != one;
  };
  CHECK(!differs([](DXRParts &) {}));
  CHECK(differs([](DXRParts &p) { p.depth = 2; }));
  CHECK(differs([](DXRParts &p) { p.flags = 0x100; }));
  CHECK(differs([](DXRParts &p) { p.bindings[2].offset = 8; }));
  CHECK(differs([](DXRParts &p) { p.bindings[0].count = 5; }));
  CHECK(differs([](DXRParts &p) { p.shaders[3].selector = 13; }));
  CHECK(differs([](DXRParts &p) { p.libraries.back() = std::make_shared<DXRLibrary>(*p.libraries.back()); }));

  // A program names the same shaders in another order each time.
  auto turned = [](DXRParts &p) {
    auto last = uint32_t(p.libraries.size() - 1);
    std::reverse(p.libraries.begin(), p.libraries.end());
    std::reverse(p.shaders.begin(), p.shaders.end());
    std::rotate(p.shaders.begin(), p.shaders.begin() + 2, p.shaders.end());
    for (auto &e : p.shaders)
      e.library = last - e.library;
    std::rotate(p.bindings.begin(), p.bindings.begin() + 1, p.bindings.end());
  };
  CHECK(!differs(turned));
  auto c = game(k);
  turned(c.parts);
  CHECK(k.kernel(c.parts, 0, root, 4) == k.kernel(a.parts, 0, root, 4));
  CHECK(k.kernel(c.parts, 1, root, 4)->parts.input(1) == one->parts.input(1));
  // Of two bindings of one shader for a register the first counts, so their
  // order is not the program's whim.
  auto twice = [&](uint32_t first, uint32_t second) {
    auto c = game(k);
    c.parts.bindings.push_back({10, 5, 0, 1, first, 1});
    c.parts.bindings.push_back({10, 5, 0, 1, second, 1});
    return k.kernel(c.parts, 1, root, 4);
  };
  auto low = twice(4, 8), high = twice(8, 4);
  CHECK(low != high && low->parts.bindings.back().offset == 8 && high->parts.bindings.back().offset == 4);

  // A shader is known as launched in the next object, too.
  CHECK(!k.wasLaunched(b.parts, 1));
  k.launched(*one);
  CHECK(k.wasLaunched(b.parts, 1) && !k.wasLaunched(b.parts, 2));

  // Nothing is kept that nobody has.
  std::weak_ptr<Kernels::Kernel> gone = two.shared();
  two = {};
  CHECK(gone.expired());
}

static void
failures() {
  Kernels k(build, read, lost);
  auto o = game(k);
  o.add(k, {{666, PVG_DXR_RAYGEN, 0}});
  auto bad = k.kernel(o.parts, 666, "", 0), good = k.kernel(o.parts, 1, "", 0);
  builds = 0;
  CHECK(!k.build(bad) && !k.ready(bad) && !k.build(bad) && builds == 2);
  failing = true;
  CHECK(!k.build(good));
  CHECK(k.build(good) && k.build(good) && good->pipeline.id == 1 && builds == 4);
  // By a thread: the launch tries it once more and hears the truth.
  auto again = k.kernel(o.parts, 666, "x", 1);
  k.ahead(again);
  while (builds < 5)
    std::this_thread::yield();
  CHECK(!k.build(again) && builds == 6);
}

static void
threads() {
  slow = true;
  builds = most = 0;
  {
    Kernels k(build, read, lost, 3);
    std::vector<std::thread> users;
    std::atomic<int> wrong = 0;
    for (int t = 0; t < 8; ++t)
      users.emplace_back([&, t] {
        user = true;
        auto o = game(k);
        for (int i = 0; i < 40; ++i) {
          o.parts.flags = i;
          for (uint32_t only = 1; only <= 3; ++only) {
            auto kernel = k.kernel(o.parts, only, "r", 1);
            if ((t + i) % 3)
              k.ahead(kernel);
            if (t % 2 && (!k.build(kernel) || kernel->pipeline.id != int(only)))
              ++wrong;
          }
        }
      });
    for (auto &u : users)
      u.join();
    CHECK(!wrong);
    // Never two threads for one kernel: the users hold them only for a moment,
    // so it may be built again later, but not by all of them.
    CHECK(builds >= 120);
    CHECK(most <= 4 + 3);
  }
  slow = false;
  CHECK(running == 0);

  // One kernel wanted by many at once is built once.
  Kernels k(build, read, lost);
  auto o = game(k);
  auto kernel = k.kernel(o.parts, 1, "", 0);
  builds = 0;
  gate = true;
  std::vector<std::thread> users;
  for (int t = 0; t < 8; ++t)
    users.emplace_back([&] {
      user = true;
      k.ahead(kernel);
      CHECK(k.build(kernel));
    });
  std::this_thread::sleep_for(std::chrono::milliseconds(5));
  gate = false;
  for (auto &u : users)
    u.join();
  CHECK(builds == 1);
}

// The next object of a program: what was launched is built at once, side by
// side, and only that.
static void
launchedBefore() {
  Kernels k(build, read, lost, 3);
  auto kernels = [&](DXRParts &parts, std::vector<uint32_t> ids) {
    std::vector<Kernels::Use> all;
    for (auto id : ids)
      all.push_back(k.kernel(parts, id, "", 0));
    return all;
  };
  auto o = game(k);
  o.add(k, {{666, PVG_DXR_RAYGEN, Missed}});
  auto first = kernels(o.parts, {1, 2, 3, 666});
  builds = 0;
  CHECK(k.buildLaunched(first) && builds == 0);
  for (int i : {0, 1})
    CHECK(k.build(first[i])), k.launched(*first[i]);
  o.add(k, {{12, PVG_DXR_CLOSEST_HIT, 0}});
  auto next = kernels(o.parts, {1, 2, 3, 666});
  slow = true;
  CHECK(next[0] != first[0] && next[1] == first[1]);
  CHECK(k.buildLaunched(next) && builds == 3); // 2 is the same as before
  CHECK(k.ready(next[0]) && k.ready(next[1]) && !k.ready(next[2]));
  // Many at once share the threads.
  for (auto &u : first)
    k.launched(*u);
  std::vector<Kernels::Use> many;
  for (uint32_t i = 1; i <= 30; ++i) {
    o.parts.flags = i;
    many.push_back(k.kernel(o.parts, 1 + i % 3, "", 0));
  }
  most = 0;
  CHECK(k.buildLaunched(many) && builds == 33 && most > 1 && most <= 4);
  slow = false;
  // One that cannot be made is no reason to leave the others half built.
  o.parts.flags = 99;
  auto bad = kernels(o.parts, {1, 666, 2});
  CHECK(!k.buildLaunched(bad) && k.ready(bad[0]) && k.ready(bad[2]));
}

// A program throws its objects away and asks for the same kernels again.
static void
keeping() {
  auto kernel = [](Kernels &k, uint32_t flags, uint32_t only = 1) {
    auto o = game(k);
    o.parts.flags = flags;
    return k.kernel(o.parts, only, "", 0);
  };
  {
    Kernels k(build, read, lost, 4, 3);
    builds = 0;
    for (int pass = 0; pass < 3; ++pass)
      for (uint32_t only = 1; only <= 3; ++only) {
        auto one = kernel(k, 0, only);
        CHECK(k.ready(one) == (pass > 0) && k.build(one) && one->pipeline.id == int(only));
      }
    CHECK(builds == 3 && held == 3);
    // Those nobody used for the longest time go first, and the unfinished.
    kernel(k, 7);
    for (uint32_t flags : {1, 2, 3, 1, 4})
      CHECK(k.build(kernel(k, flags)));
    CHECK(builds == 7 && held == 3);
    CHECK(!k.ready(kernel(k, 2)) && k.ready(kernel(k, 1)) && k.ready(kernel(k, 3)) && k.ready(kernel(k, 4)));
    // One in use is not among them.
    auto mine = kernel(k, 1);
    for (uint32_t flags : {11, 12, 13, 14})
      CHECK(k.build(kernel(k, flags)));
    CHECK(k.ready(mine) && mine->pipeline.id == 1 && held == 4);
    // With the GPU all of them are lost.
    gpuLost = true;
    mine = {};
    gpuLost = false;
    CHECK(held == 3 && !k.ready(kernel(k, 1)) && k.ready(kernel(k, 12)));
    gpuLost = true;
    auto dead = kernel(k, 14);
    CHECK(!k.ready(dead) && !dead->pipeline.id && held == 2);
    gpuLost = false;
  }
  CHECK(!held);
  {
    // By their bytes: one of 100 goes when there would be more than 250.
    Kernels k(build, read, lost, 4, 99, 250);
    for (uint32_t flags : {1, 2, 1, 3})
      CHECK(k.build(kernel(k, flags)));
    CHECK(held == 2 && !k.ready(kernel(k, 2)) && k.ready(kernel(k, 1)) && k.ready(kernel(k, 3)));
    auto mine = kernel(k, 1), other = kernel(k, 3); // in use: not counted
    for (uint32_t flags : {4, 5, 6})
      CHECK(k.build(kernel(k, flags)));
    CHECK(held == 4);
  }
  CHECK(!held);
  {
    Kernels k(build, read, lost, 4, 99, 50); // one alone is too much
    CHECK(k.build(kernel(k, 1)));
    CHECK(!held);
  }
  // Many threads take and leave more kernels than are kept.
  std::atomic<int> wrong = 0;
  {
    Kernels k(build, read, lost, 4, 2);
    std::vector<std::thread> users;
    for (int t = 0; t < 8; ++t)
      users.emplace_back([&, t] {
        user = true;
        for (int i = 0; i < 1500; ++i) {
          auto one = kernel(k, (t * 7 + i) % 5, 1 + i % 2);
          wrong += !k.build(one) || !k.ready(one) || one->pipeline.id != 1 + i % 2;
        }
      });
    for (auto &u : users)
      u.join();
    CHECK(!wrong && held <= 2);
  }
  CHECK(!held);
}

// An object goes while its kernels wait and are being built, and the device
// right behind it: nothing is left then, and nothing waits for the rest.
static void
end() {
  builds = 0;
  gate = true;
  std::thread later;
  {
    Kernels k(build, read, lost, 2);
    {
      auto o = game(k);
      std::vector<Kernels::Use> mine;
      for (uint32_t i = 0; i < 50; ++i) {
        o.parts.flags = 1000 + i;
        mine.push_back(k.kernel(o.parts, 1, "", 0));
        k.ahead(mine.back());
      }
      while (running < 2)
        std::this_thread::yield();
      later = std::thread([] {
        std::this_thread::sleep_for(std::chrono::milliseconds(5));
        gate = false;
      });
    }
    CHECK(running == 0);
  }
  CHECK(builds <= 50 && !held);
  later.join();
  // Again and again, to meet every moment.
  for (int i = 0; i < 300; ++i) {
    Kernels k(build, read, lost, 3);
    auto o = game(k);
    std::vector<Kernels::Use> mine;
    for (uint32_t only = 1; only <= 3; ++only) {
      mine.push_back(k.kernel(o.parts, only, "", 0));
      k.ahead(mine.back());
    }
    if (i % 3 == 0)
      CHECK(k.build(mine[1]));
    mine.clear();
    CHECK(running == 0);
  }
}

static void
rememberedAcrossRuns() {
  const char *dir = "/tmp/dxr_remembered_test_dir";
  mkdir(dir, 0755);
  auto clean_dir = [&]() {
    if (DIR *d = opendir(dir)) {
      while (struct dirent *e = readdir(d)) {
        if (e->d_name[0] == '.')
          continue;
        std::string p = std::string(dir) + "/" + e->d_name;
        std::remove(p.c_str());
      }
      closedir(d);
    }
  };
  auto count_tmp_files = [&]() {
    int n = 0;
    if (DIR *d = opendir(dir)) {
      while (struct dirent *e = readdir(d)) {
        std::string name(e->d_name);
        if (name.size() >= 4 && name.compare(name.size() - 4, 4, ".tmp") == 0)
          ++n;
      }
      closedir(d);
    }
    return n;
  };
  clean_dir();
  const std::string path = std::string(dir) + "/dxr-launched.bin";

  // Run 1: launch only raygen 1 out of {1, 2, 3}.
  builds = 0;
  {
    Kernels k(build, read, lost, 2);
    k.loadRemembered(path);
    auto o = game(k);
    auto k1 = k.kernel(o.parts, 1, "", 0);
    CHECK(k.build(k1));
    k.launched(*k1);
    CHECK(builds == 1);
  }
  CHECK(!held && count_tmp_files() == 0);

  // Run 2: fresh Kernels instance loads the persisted launched set and
  // asynchronously prewarms only raygen 1, leaving 2 and 3 untouched.
  builds = 0;
  {
    Kernels k(build, read, lost, 2);
    k.loadRemembered(path);
    auto o = game(k);
    std::vector<Kernels::Use> all;
    for (uint32_t only : {1u, 2u, 3u})
      all.push_back(k.kernel(o.parts, only, "", 0));
    CHECK(k.buildLaunched(all));
    CHECK(builds == 0); // not launched in this process yet
    k.prewarmRemembered(all);
    for (int i = 0; i < 200 && !k.ready(all[0]); ++i)
      std::this_thread::sleep_for(std::chrono::milliseconds(1));
    CHECK(k.ready(all[0]));
    CHECK(!k.ready(all[1]) && !k.ready(all[2]));
    CHECK(builds == 1);
  }
  CHECK(!held);

  // Concurrent launches from 8 threads on 64 distinct shaders must not race on
  // temp filenames or let an older snapshot overwrite a newer one on disk.
  std::remove(path.c_str());
  constexpr int kThreads = 8;
  constexpr int kPerThread = 8;
  constexpr int kTotal = kThreads * kPerThread;
  auto make_many = [&](Kernels &k) {
    Object o;
    o.parts.depth = 1;
    std::vector<Kernels::Use> uses;
    for (int i = 0; i < kTotal; ++i)
      o.add(k, {{uint32_t(i + 1), PVG_DXR_RAYGEN, 0}});
    for (int i = 0; i < kTotal; ++i)
      uses.push_back(k.kernel(o.parts, uint32_t(i + 1), "", 0));
    return uses;
  };
  builds = 0;
  {
    Kernels k(build, read, lost, 2);
    k.loadRemembered(path);
    auto uses = make_many(k);
    std::atomic<int> ready_threads{0};
    std::vector<std::thread> workers;
    for (int t = 0; t < kThreads; ++t) {
      workers.emplace_back([&, t]() {
        ready_threads.fetch_add(1);
        while (ready_threads.load() < kThreads)
          std::this_thread::yield();
        for (int j = 0; j < kPerThread; ++j)
          k.launched(*uses[t * kPerThread + j]);
      });
    }
    for (auto &w : workers)
      w.join();
  }
  CHECK(!held && count_tmp_files() == 0);
  // Every single one of the 64 concurrently launched shaders must be persisted.
  builds = 0;
  {
    Kernels k(build, read, lost, 4);
    k.loadRemembered(path);
    auto uses = make_many(k);
    k.prewarmRemembered(uses);
    for (int i = 0; i < 1000; ++i) {
      int done = 0;
      for (auto &u : uses)
        done += k.ready(u);
      if (done == kTotal)
        break;
      std::this_thread::sleep_for(std::chrono::milliseconds(1));
    }
    int done = 0;
    for (auto &u : uses)
      done += k.ready(u);
    CHECK(done == kTotal && builds == kTotal);
  }
  CHECK(!held && count_tmp_files() == 0);

  // Two independent Kernels instances writing to the same path must never
  // collide on temp filenames or leave a corrupt file or stale .tmp files.
  std::remove(path.c_str());
  {
    Kernels k1(build, read, lost, 1), k2(build, read, lost, 1);
    k1.loadRemembered(path);
    k2.loadRemembered(path);
    auto u1 = make_many(k1), u2 = make_many(k2);
    std::thread t1([&]() {
      for (int i = 0; i < 16; ++i)
        k1.launched(*u1[i]);
    });
    std::thread t2([&]() {
      for (int i = 16; i < 32; ++i)
        k2.launched(*u2[i]);
    });
    t1.join();
    t2.join();
  }
  CHECK(!held && count_tmp_files() == 0);

  // Corrupt file is ignored cleanly.
  if (FILE *f = std::fopen(path.c_str(), "wb")) {
    const char junk[] = "BAD!";
    std::fwrite(junk, 1, sizeof(junk), f);
    std::fclose(f);
  }
  builds = 0;
  {
    Kernels k(build, read, lost, 2);
    k.loadRemembered(path);
    auto o = game(k);
    std::vector<Kernels::Use> all{k.kernel(o.parts, 1, "", 0)};
    k.prewarmRemembered(all);
    std::this_thread::sleep_for(std::chrono::milliseconds(10));
    CHECK(!k.ready(all[0]) && builds == 0);
  }
  clean_dir();
}

int
main(int argc, char **argv) {
  if (argc == 5)
    return reduce(argv);
  user = true;
  sharing();
  failures();
  threads();
  launchedBefore();
  rememberedAcrossRuns();
  keeping();
  end();
  CHECK(!held && !misplaced);
  printf("Ray tracing kernels: sharing, failures, threads and the end %s\n", failed ? "FAILED" : "passed");
  return failed != 0;
}
