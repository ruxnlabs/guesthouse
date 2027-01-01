// SPDX-License-Identifier: MIT
// The depth slices of a volume that an unordered access view shows. Metal has
// no view of some of a volume's planes: the shader gets the range from the
// descriptor and adds the first plane itself (airconv, nt/volume_view.hpp).
#pragma once

#include <algorithm>
#include <cstdint>

namespace dxmt {

struct DepthRange {
  uint32_t first, count;
};

// depth: of the first level. count: all ones for the rest of the planes.
inline DepthRange
DepthRangeOfView(uint32_t depth, uint32_t level, uint32_t first, uint32_t count) {
  const uint32_t planes = level < 32 ? std::max(depth >> level, 1u) : 1u;
  if (first >= planes)
    return {0, 0};
  return {first, std::min(count, planes - first)};
}

// The descriptor's second word, laid out as for a view of a texel buffer.
inline uint64_t
DepthRangeMetadata(DepthRange range) {
  return uint64_t(range.count) << 32 | range.first;
}

} // namespace dxmt
