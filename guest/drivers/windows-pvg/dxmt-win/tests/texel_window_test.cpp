// SPDX-License-Identifier: MIT
#include "../pvg_texel_window.hpp"
#include <cassert>
#include <cstdio>
#include <initializer_list>

static PvgTexelWindow check(uint64_t bytes, uint32_t stride, uint64_t first, uint32_t count) {
  PvgTexelWindow w;
  assert(pvgTexelWindow(bytes, stride, first, count, w));
  const uint64_t component = stride == 12 ? 4 : stride;
  const uint64_t length = w.length ? w.length : bytes;
  assert(!(w.offset % 16) && !(w.offset % stride));
  assert(w.offset + length <= bytes);
  assert(length / component <= (1u << 28));
  assert(w.offset + uint64_t(w.first) * stride == first * stride);
  assert((uint64_t(w.first) + count) * stride <= length);
  return w;
}

int main() {
  constexpr uint64_t cap = 1u << 28;
  for (uint32_t stride : {1u, 2u, 4u, 8u, 12u, 16u}) {
    const uint64_t limit = cap * (stride == 12 ? 4 : stride);
    const uint64_t elements = limit / stride;
    const auto full = check(cap, stride, 1, 13);
    assert(!full.offset && !full.length && full.first == 1);
    check(UINT32_MAX, stride, UINT32_MAX / stride - 1, 1);
    if (limit > UINT32_MAX)
      continue;
    check(limit, stride, elements - 1, 1);
    // A view starting in a second window, and one straddling a boundary.
    const auto a = check(limit + 4096, stride, elements + 5, 23);
    const auto b = check(limit + 4096, stride, elements + 30, 1);
    assert(a.offset && a.offset == b.offset && a.length == b.length);
    check(limit + 4096, stride, elements - 5, 26);
    for (unsigned i = 0; i != 128; ++i)
      check(limit + 4096, stride, elements + i - 64, 69);
  }
  PvgTexelWindow w;
  assert(!pvgTexelWindow(cap, 0, 0, 1, w));
  assert(!pvgTexelWindow(cap, 1, 0, 0, w));
  assert(!pvgTexelWindow(cap, 12, UINT64_MAX, 2, w));
  assert(!pvgTexelWindow(cap, 12, cap / 12, 1, w));
  assert(!pvgTexelWindow(cap + 1, 1, 0, cap + 1, w));
  assert(!pvgTexelWindow(UINT32_MAX, 12, 1, cap / 3, w));
  assert(!pvgTexelWindow(UINT64_MAX, 4, 0, 1, w));
  puts("D3D12 typed buffer windows, offsets, bounds and alignment passed");
}
