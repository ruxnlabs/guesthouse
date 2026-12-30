// SPDX-License-Identifier: MIT
#include "../pvg_dispatch_guard.hpp"
#include <algorithm>
#include <cassert>
#include <cstdio>
#include <cstdlib>
#include <fstream>
#include <iterator>
#include <vector>

using namespace dxmt;

extern "C" void run_dxmt_dispatch_guard(uint32_t *slots, uint32_t i);
extern "C" void run_dxmt_indirect_expand(const uint32_t *args, const uint32_t *count, const uint32_t *params,
                                         uint32_t *draws, uint32_t *roots, uint32_t i);

// Usual sizes, the edges of the limits, and what stray memory looks like: a
// colour, an address, a float, all ones, three small numbers that multiply.
static const uint32_t kSizes[][3] = {
    {8525, 1, 1}, {64, 1, 1}, {0, 1, 1}, {1, 0, 1}, {1, 1, 0}, {0, 0, 0}, {65535, 1, 1}, {1, 65535, 1},
    {65535, 256, 1}, {4096, 4096, 1}, {4096, 4096, 2}, {65535, 257, 1}, {65536, 1, 1}, {1, 1, 65536},
    {256, 256, 256}, {257, 256, 256}, {60000, 60000, 60000}, {0x781e03c0, 0x781e03c0, 0x781e03c0},
    {0x0000023c, 0x5bedc360, 1}, {0x3f800000, 1, 1}, {~0u, ~0u, ~0u}, {~0u, 0, ~0u}, {1u << 31, 1u << 31, 4},
    {1u << 16, 1u << 16, 1u << 16},
};
constexpr uint32_t kCount = std::size(kSizes);

static void
guard() {
  DispatchGuardSlot slots[kCount + 1] = {};
  for (uint32_t i = 0; i < kCount; i++)
    slots[i].source = (uint64_t)kSizes[i];
  for (int again = 0; again < 2; again++) // a list can be executed twice
    for (uint32_t i = 0; i < kCount; i++)
      run_dxmt_dispatch_guard(reinterpret_cast<uint32_t *>(slots), i);
  uint32_t refused = 0, unusual = 0;
  for (uint32_t i = 0; i < kCount; i++) {
    auto &size = kSizes[i];
    bool large = DispatchTooLarge(size[0], size[1], size[2]);
    bool many = !large && DispatchUnusual(size[0], size[1], size[2]);
    refused += large;
    unusual += many;
    for (int k = 0; k < 3; k++) {
      assert(slots[i].told[k] == (large || many ? size[k] : 0));
      // An empty dispatch may keep its odd counts or not, it runs nothing.
      assert(large ? !slots[i].groups[k] : slots[i].groups[k] == size[k] || !(size[0] && size[1] && size[2]));
    }
    assert(slots[i].source == (uint64_t)size);
    assert(std::all_of(slots[i].groups, slots[i].groups + 3, [](uint32_t n) { return n <= kMostDispatchGroups; }));
  }
  // All of Direct3D's sizes run, however many groups that is.
  assert(refused == 8 && unusual == 4 && !slots[kCount].groups[0] && !slots[kCount].told[0]);
}

// Commands of root constant and size, as with a count buffer.
static void
expand(uint32_t mode, uint32_t limit) {
  std::vector<uint32_t> args, draws(kCount * 3 + 4, 0xabababab), roots(kCount, 0);
  for (auto &size : kSizes) {
    args.push_back(7 + args.size());
    args.insert(args.end(), size, size + 3);
  }
  const uint32_t params[12] = {4, kCount, 1, 1, 3, 1, 1, mode, 0, 0, 1, 0};
  std::fill_n(draws.end() - 4, 3, 0);
  for (uint32_t i = 0; i < kCount + 3; i++)
    run_dxmt_indirect_expand(args.data(), &limit, params, draws.data(), roots.data(), i);
  bool any = false;
  for (uint32_t i = 0; i < kCount; i++) {
    auto &s = kSizes[i];
    bool empty = !s[0] || !s[1] || !s[2];
    bool large = mode == 1 ? RaysTooLarge(s[0], s[1], s[2]) : DispatchTooLarge(s[0], s[1], s[2]);
    bool many = mode == 2 && !large && DispatchUnusual(s[0], s[1], s[2]);
    bool runs = i < limit && !large && !empty;
    uint32_t want[3] = {mode == 1 ? (s[0] + 15) / 16 : s[0], mode == 1 ? (s[1] + 3) / 4 : s[1], s[2]};
    for (int k = 0; k < 3; k++)
      assert(draws[3 * i + k] == (runs ? want[k] : 0));
    assert(roots[i] == (runs ? args[4 * i] : 0));
    any |= i < limit && (large || many);
  }
  auto *note = &draws[3 * kCount];
  assert(any == (note[0] && note[1] && note[2]));
  if (any)
    assert(std::any_of(std::begin(kSizes), std::end(kSizes), [&](auto &s) { return std::equal(s, s + 3, note); }));
  assert(note[3] == 0xabababab);
}

int
main(int argc, char **argv) {
  assert(RaysTooLarge(1u << 16, 1u << 15, 1) && !RaysTooLarge(1u << 15, 1u << 15, 1) && RaysTooLarge(1u << 15, 1u << 15, 2));
  // No rays at all is not too many, whatever the other sides say.
  assert(!RaysTooLarge(~0u, ~0u, 0) && !RaysTooLarge(~0u, 0, 1) && RaysTooLarge(~0u, ~0u, ~0u));
  guard();
  for (uint32_t limit : {0u, 5u, kCount, 1000u}) {
    expand(1, limit);
    expand(2, limit);
  }
  // Draws keep their arguments as they are.
  const uint32_t args[4] = {3, 70000, 5, 6}, params[8] = {4, 1, 0, 0, 4, 0, 0, 0};
  uint32_t draws[5] = {0, 0, 0, 0, 9}, none = 0;
  run_dxmt_indirect_expand(args, params, params, draws, &none, 0);
  assert(std::equal(args, args + 4, draws) && draws[4] == 9);

  assert(!ShaderProgramId(nullptr, 0) && !ShaderProgramId(args, sizeof(args)));
  if (argc == 3) {
    std::ifstream file(argv[1], std::ios::binary);
    std::vector<char> code((std::istreambuf_iterator<char>(file)), {});
    assert(ShaderProgramId(code.data(), code.size()) == strtoull(argv[2], nullptr, 16));
    for (size_t n = 0; n < code.size(); n += 97)
      ShaderProgramId(code.data(), n); // cut short: no read past the end
  }
  puts("dispatch_guard_test: PASS");
}
