// SPDX-License-Identifier: MIT
// Random command lists whose tables change until the last moment, on a stand-in
// for the GPU that runs commands only when they are handed over. Each launch
// must meet the kernel of the shader its record names just then, as if every
// kernel had been one. dxmt_ray_ask is the real one (ray-launch.py).
#include "../pvg_ray_launch.hpp"
#include <cstdio>
#include <cstring>
#include <deque>
#include <functional>
#include <random>
#include <vector>

using namespace dxmt;
extern "C" void run_ray_ask(const RayAsk *, RayAnswer *, uint32_t);

static int failed;
#define CHECK(x) ((x) ? (void)0 : (void)(failed++ < 10 && printf("FAIL line %d: %s\n", __LINE__, #x)))

constexpr uint32_t kShaders = 9, kUnknown = 77; // of the state object: 1 to kShaders
struct Table {
  uint32_t identifier[8];
};
struct Desc {
  uint64_t raygen, size;
  uint32_t rest[22];
};
static_assert(sizeof(Desc) == 104);

using Command = std::function<void()>;
struct Segment {
  Segment *next = nullptr;
  RayAsk ask{};
  bool beside = false;
  std::function<void(uint32_t)> run; // the launch, with the kernel it got
  std::vector<Command> behind;
};

struct Gpu {
  std::vector<Command> open; // encoded, not handed over
  uint32_t handed = 0, asked = 0, longest = 0;
  uint32_t loseAt = ~0u;     // this ask is never answered
  uint32_t failing = 0;      // a shader whose kernel cannot be made
  uint32_t built = ~0u;      // a bit for each shader that has its kernel
  Command meanwhile;         // what another queue does while one is made

  void
  flush() {
    auto now = std::move(open);
    open.clear();
    for (auto &c : now)
      c();
    ++handed;
  }

  bool
  ask(Segment *const *s, uint32_t n, RayAnswer *out) {
    CHECK(n && n <= kMostRayAsks);
    longest = n > longest ? n : longest;
    std::vector<RayAsk> asks;
    for (uint32_t i = 0; i < n; ++i)
      asks.push_back(s[i]->ask);
    std::vector<RayAnswer> answers(n);
    open.push_back([&] {
      for (uint32_t i = 0; i < n; ++i)
        run_ray_ask(asks.data(), answers.data(), i);
    });
    if (asked++ == loseAt)
      return false;
    flush();
    memcpy(out, answers.data(), n * sizeof(*out));
    return true;
  }
  bool
  build(Segment &, uint32_t shader, bool &again) {
    if (shader == failing)
      return false;
    if (shader > kShaders || built >> shader & 1)
      return true;
    built |= 1u << shader;
    again = true;
    if (meanwhile)
      meanwhile();
    return true;
  }
  uint32_t
  kernel(Segment &, uint32_t shader) {
    CHECK(shader > kShaders || built >> shader & 1);
    return shader <= kShaders ? shader : 0;
  }
  void launch(Segment &s, uint32_t k) {
    open.push_back([&s, k] { s.run(k); });
  }
  void rest(Segment &s) {
    for (auto &c : s.behind)
      open.push_back(c);
  }
};

struct Event {
  uint32_t launch, shader, value;
  bool operator==(const Event &o) const { return launch == o.launch && shader == o.shader && value == o.value; }
};

struct List {
  std::mt19937 random;
  std::vector<Table> tables = std::vector<Table>(6);
  std::deque<Segment> segments;
  std::deque<RayRecord> records;
  std::deque<std::array<uint32_t, 3>> counts;
  std::vector<Command> before;
  std::vector<Event> log, expected;
  std::vector<Command> plain;              // the same list, launches as one kernel would run them
  uint32_t value = 0, serial = 0;

  explicit List(uint32_t seed) : random(seed) {}
  uint32_t of(uint32_t n) { return random() % n; }

  void
  both(Command c) {
    (segments.empty() ? before : segments.back().behind).push_back(c);
    plain.push_back(c);
  }

  static uint32_t
  named(const Desc &d) {
    if (!d.raygen || d.size < 32)
      return 0;
    auto id = reinterpret_cast<Table *>(d.raygen)->identifier[0];
    return id <= kShaders ? id : 0;
  }

  void
  launch(bool beside) {
    auto &s = segments.emplace_back();
    s.beside = beside;
    auto &record = records.emplace_back();
    memset(&record, 0, sizeof(record));
    s.ask.record = reinterpret_cast<uint64_t>(&record);
    Desc d{};
    d.raygen = of(12) ? reinterpret_cast<uint64_t>(&tables[of(tables.size())]) : 0;
    d.size = of(12) ? 32 + 32 * of(3) : 31;
    d.rest[21] = ++serial;
    uint32_t id = serial;
    std::array<uint32_t, 3> *groups = nullptr;
    if (of(3)) {
      memcpy(&record, &d, sizeof(d));
    } else { // the expansion has copied it
      memcpy(&record, &d, sizeof(d));
      groups = &counts.emplace_back(std::array<uint32_t, 3>{of(4), 1 + of(2), 1});
      s.ask.counts = reinterpret_cast<uint64_t>(groups);
    }
    // Launches change the pictures the next commands read.
    s.run = [this, &record, groups, id](uint32_t kernel) {
      Desc now;
      memcpy(&now, &record, sizeof(now));
      CHECK(now.rest[21] == id && !record.foreign);
      if (groups && !((*groups)[0] && (*groups)[1] && (*groups)[2]))
        return; // the GPU launches nothing
      if (named(now) != kernel)
        record.foreign = 1; // what the kernel does
      else
        log.push_back({id, kernel, value = value * 31 + kernel});
      CHECK(!record.foreign);
    };
    plain.push_back([this, d, groups, id] {
      if (groups && !((*groups)[0] && (*groups)[1] && (*groups)[2]))
        return;
      if (uint32_t shader = named(d))
        expected.push_back({id, shader, value = value * 31 + shader});
    });
  }

  // A copy, a dispatch or the CPU of another program's making: it writes a
  // record, and what it writes may hang on what ran before.
  void
  write() {
    auto to = of(tables.size());
    auto what = of(4);
    uint32_t shader = of(10) ? 1 + of(kShaders) : of(2) ? kUnknown : 0;
    if (what < 2)
      both([this, to, shader] { tables[to].identifier[0] = shader; });
    else if (what == 2)
      both([this, to] { tables[to].identifier[0] = 1 + value % kShaders; });
    else if (!counts.empty())
      both([c = &counts[of(counts.size())], this, n = of(3)] { (*c)[0] = n * (value & 1); });
  }

  void
  build() {
    for (auto &t : tables)
      t.identifier[0] = 1 + of(kShaders);
    for (uint32_t i = 0, n = of(40); i < n; ++i) {
      if (of(2)) {
        write();
      } else {
        launch(false);
        // Side by side: nothing between them, so nothing changes a record.
        for (uint32_t k = of(4) ? 0 : of(100); k; --k)
          launch(true);
      }
    }
    for (size_t i = 1; i < segments.size(); ++i)
      segments[i - 1].next = &segments[i];
  }

  void
  reset(const std::vector<Table> &t, const std::deque<std::array<uint32_t, 3>> &c) {
    tables = t;
    for (size_t i = 0; i < c.size(); ++i)
      counts[i] = c[i];
    value = 0;
  }
};

int
main() {
  uint32_t launches = 0, round = 0, longest = 0;
  for (uint32_t seed = 0; seed < 4000; ++seed) {
    List l(seed);
    l.build();
    auto tables = l.tables;
    auto counts = l.counts;
    for (auto &c : l.plain)
      c();
    // A list may be executed again, with other tables.
    for (int again = 0; again < 2; ++again) {
      l.reset(tables, counts);
      l.log.clear();
      Gpu gpu;
      for (auto &c : l.before)
        gpu.open.push_back(c);
      CHECK(l.segments.empty() || EncodeRayLaunches<uint32_t>(&l.segments.front(), gpu));
      gpu.flush();
      CHECK(l.log == l.expected);
      if (l.log.size() != l.expected.size() || !(l.log == l.expected))
        failed += 0;
      launches += l.log.size();
      round += gpu.handed - 1;
      longest = gpu.longest > longest ? gpu.longest : longest;
    }
    // Kernels are made on the way, and a table changes meanwhile. Whatever a
    // record names in the end, the launch meets that kernel (Segment::run).
    if (!l.segments.empty()) {
      l.reset(tables, counts);
      Gpu gpu;
      gpu.built = 0;
      gpu.meanwhile = [&] { l.tables[l.of(l.tables.size())].identifier[0] = 1 + l.of(kShaders); };
      for (auto &c : l.before)
        gpu.open.push_back(c);
      CHECK(EncodeRayLaunches<uint32_t>(&l.segments.front(), gpu));
      gpu.flush();
    }
    if (l.expected.size() < 3)
      continue;
    // The GPU is lost at an ask, or a kernel cannot be made: what ran till then
    // is right, and nothing behind it is encoded.
    for (int how = 0; how < 2; ++how) {
      l.reset(tables, counts);
      l.log.clear();
      Gpu gpu;
      if (how)
        gpu.failing = l.expected[l.expected.size() / 2].shader;
      else
        gpu.loseAt = 1;
      for (auto &c : l.before)
        gpu.open.push_back(c);
      bool ok = EncodeRayLaunches<uint32_t>(&l.segments.front(), gpu);
      CHECK(!ok || (!how && gpu.asked < 2));
      if (ok)
        continue;
      CHECK(l.log.size() <= l.expected.size());
      for (size_t i = 0; i < l.log.size(); ++i)
        CHECK(l.log[i] == l.expected[i]);
      for (auto &e : l.log)
        CHECK(!how || e.shader != gpu.failing);
    }
  }
  CHECK(longest == kMostRayAsks);
  printf("Ray launches: %s, %u launches, %u round trips, up to %u asked at once\n", failed ? "FAILED" : "passed", launches,
         round, longest);
  return failed != 0;
}
