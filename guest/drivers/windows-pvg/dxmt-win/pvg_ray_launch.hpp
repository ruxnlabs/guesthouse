// SPDX-License-Identifier: MIT
// Gives each DispatchRays its kernel when its command list is executed. The
// shader stands in the program's table in GPU memory, where copies, shaders and
// the CPU may change it until the launch runs. So the commands end in front of
// a launch, the GPU says what its record names (helpers/dxmt_ray_ask.ll), and
// only then is the launch encoded, with exactly that kernel. Nothing is guessed.
// No Windows and no Metal in here, for tests/ray_launch_test.cpp.
#pragma once
#include <cstddef>
#include <cstdint>

namespace dxmt {

// One launch for the kernel that asks. The layout is that of the helper.
struct RayAsk {
  uint64_t record; // GPU address of the launch's D3D12_DISPATCH_RAYS_DESC
  uint64_t counts; // GPU address of an indirect launch's thread groups, or 0
};
struct RayAnswer {
  uint32_t shader; // the first word of the identifier, 0 if nothing is launched
  uint32_t given;  // 1 once the GPU wrote it
};
// Asked at once. The asks go into the command stream, which takes 4 KiB.
constexpr uint32_t kMostRayAsks = 64;
static_assert(sizeof(RayAsk) * kMostRayAsks <= 4096);

// A launch's own copy of the D3D12_DISPATCH_RAYS_DESC, with a word behind it in
// which the kernel says that it met another shader's record (PVG_DXR_FOREIGN).
struct RayRecord {
  uint32_t desc[26];
  uint32_t foreign, pad;
};
static_assert(offsetof(RayRecord, foreign) == 104 && sizeof(RayRecord) == 112);

// Segment: a launch of the pass and the commands up to the next one.
//   next, ask, beside (nothing stands between it and the launch before, so
//   that one cannot have changed its record)
// Ops:
//   bool ask(Segment *const *, uint32_t n, RayAnswer *)   the commands so far
//     run and end, then the answers; false when the GPU's work is lost
//   bool build(Segment &, uint32_t shader, bool &again)   makes the kernel if it
//     is not there yet, and then says again; false: none can be made
//   Kernel kernel(Segment &, uint32_t shader)             an empty one: the
//     program's table names no such shader
//   void launch(Segment &, Kernel &)                      the launch
//   void rest(Segment &)                                  what stands behind it
// False: the rest must not run.
template <typename Kernel, typename Segment, typename Ops>
bool
EncodeRayLaunches(Segment *first, Ops &ops) {
  for (Segment *s = first; s;) {
    Segment *group[kMostRayAsks];
    RayAnswer answers[kMostRayAsks] = {};
    uint32_t n = 0;
    do {
      group[n++] = s;
      s = s->next;
    } while (s && s->beside && n < kMostRayAsks);
    // While a kernel is made other queues go on and may change a record. That
    // ends: each time round there is one kernel more.
    for (bool again = true; again;) {
      again = false;
      if (!ops.ask(group, n, answers))
        return false;
      for (uint32_t i = 0; i < n; ++i)
        if (!answers[i].given || (answers[i].shader && !ops.build(*group[i], answers[i].shader, again)))
          return false;
    }
    for (uint32_t i = 0; i < n; ++i) {
      if (Kernel kernel = answers[i].shader ? ops.kernel(*group[i], answers[i].shader) : Kernel{})
        ops.launch(*group[i], kernel);
      ops.rest(*group[i]);
    }
  }
  return true;
}

} // namespace dxmt
