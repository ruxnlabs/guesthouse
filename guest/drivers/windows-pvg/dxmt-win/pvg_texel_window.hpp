// SPDX-License-Identifier: MIT
#pragma once
#include <cstdint>

// The bridge accepts at most 16384^2 texels in one texture buffer and a
// 16-byte aligned offset. Keep the whole resource view whenever possible.
// For larger resources share one view per window, except for slices that
// straddle windows. RGB32 consists of three R32 texels per D3D element.
struct PvgTexelWindow {
  uint32_t offset = 0;
  uint32_t length = 0; // zero selects the existing full allocation view
  uint32_t first = 0;
};

inline bool
pvgTexelWindow(uint64_t bytes, uint32_t stride, uint64_t first, uint32_t count, PvgTexelWindow &view) {
  constexpr uint64_t max_texels = 1u << 28;
  if (!stride || !count || bytes > UINT32_MAX || first > bytes / stride || count > bytes / stride - first)
    return false;
  const uint64_t limit = max_texels * (stride == 12 ? 4 : stride);
  if (bytes <= limit) {
    view = {0, 0, static_cast<uint32_t>(first)};
    return true;
  }
  // Start on a whole element as well as a Metal alignment boundary.
  const uint64_t alignment = stride == 12 ? 48 : 16;
  const uint64_t span = limit - limit % alignment;
  const uint64_t start = first * stride;
  const uint64_t end = start + uint64_t(count) * stride;
  uint64_t base = start - start % span;
  if (end - base > limit)
    base = start - start % alignment;
  if (end - base > limit)
    return false;
  const uint64_t length = bytes - base < limit ? bytes - base : limit;
  view = {static_cast<uint32_t>(base), static_cast<uint32_t>(length), static_cast<uint32_t>((start - base) / stride)};
  return true;
}
