// SPDX-License-Identifier: MIT
// Limits of a dispatch, and what the GPU checks them in. The kernels are
// helpers/dxmt_dispatch_guard.ll and dxmt_indirect_expand.ll.
#pragma once

#include <cstddef>
#include <cstdint>
#include <cstring>

namespace dxmt {

// Direct3D's limits: thread groups in a dimension, rays of a DispatchRays.
constexpr uint32_t kMostDispatchGroups = 65535;
constexpr uint64_t kMostRays = 1u << 30;
// More groups than this together are allowed, but said once in the log.
constexpr uint64_t kUsualDispatchTotal = 1u << 24;

inline bool
DispatchTooLarge(uint32_t x, uint32_t y, uint32_t z) {
  if (!x || !y || !z)
    return false;
  return x > kMostDispatchGroups || y > kMostDispatchGroups || z > kMostDispatchGroups;
}

// Of a dispatch that is not too large.
inline bool
DispatchUnusual(uint32_t x, uint32_t y, uint32_t z) {
  return uint64_t(x) * y * z > kUsualDispatchTotal;
}

inline bool
RaysTooLarge(uint32_t width, uint32_t height, uint32_t depth) {
  if (!width || !height || !depth)
    return false;
  uint64_t plane = uint64_t(width) * height;
  return plane > kMostRays || plane * depth > kMostRays;
}

struct DispatchGuardSlot {
  uint64_t source; // GPU address of the application's counts
  uint32_t groups[3];
  uint32_t told[3]; // for the log
};
static_assert(sizeof(DispatchGuardSlot) == 32 && offsetof(DispatchGuardSlot, groups) == 8);

// One guard dispatch checks up to so many commands of an ExecuteIndirect.
constexpr uint32_t kDispatchGuardSlots = 32;

// A recorded dispatch whose counts the GPU checks: looked at once the GPU is
// done with the list, when its allocator is reset.
struct DispatchGuardNote {
  const uint32_t *told;
  uint64_t shader;
  bool rays;
};

// The number the driver's log and dumps give a shader: FNV-1a over the program
// in its container, from the version word on.
inline uint64_t
ShaderProgramId(const void *container, size_t bytes) {
  auto *base = static_cast<const uint8_t *>(container);
  auto word = [&](size_t at) {
    uint32_t v = 0;
    if (at <= bytes && bytes - at >= 4)
      memcpy(&v, base + at, 4);
    return v;
  };
  if (!base || bytes < 32 || word(0) != 0x43425844)
    return 0;
  uint32_t chunks = word(28);
  for (uint32_t i = 0; i < chunks && i < 64; i++) {
    size_t at = word(32 + 4 * size_t(i));
    uint32_t tag = word(at);
    if (tag != 0x4c495844 && tag != 0x58454853 && tag != 0x52444853) // DXIL, SHEX, SHDR
      continue;
    size_t size = size_t(word(at + 12)) * 4;
    if (at > bytes || bytes - at < 8 || size > bytes - at - 8)
      return 0;
    uint64_t h = 0xcbf29ce484222325ull;
    for (size_t k = 0; k < size; k++)
      h = (h ^ base[at + 8 + k]) * 0x100000001b3ull;
    return h;
  }
  return 0;
}

} // namespace dxmt
