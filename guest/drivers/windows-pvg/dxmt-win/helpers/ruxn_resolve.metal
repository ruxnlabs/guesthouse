// SPDX-License-Identifier: MIT
// Full colour averages use a Metal store action. These shaders cover a
// sub-rectangle, minimum/maximum, depth, stencil and sample-preserving copies.
#ifdef __METAL_VERSION__
#include <metal_stdlib>
using namespace metal;
#endif

// AVERAGE is legal only for floating point and normalized formats.
// Keep integer values in their native width, even on the unused arm.
template <typename T> inline T resolve_average(T value, unsigned) { return value; }
inline float resolve_average(float value, unsigned count) { return value / count; }
#ifdef __METAL_VERSION__
inline float4 resolve_average(float4 value, unsigned count) { return value / float(count); }
#endif

template <typename Image, typename XY>
inline auto resolve_samples(Image src, XY xy, unsigned mode, unsigned sample) {
    if (!mode)
        return src.read(xy, sample);
    auto value = src.read(xy, 0u);
    unsigned count = src.get_num_samples();
    for (unsigned i = 1; i < 8 && i < count; ++i) {
        auto next = src.read(xy, i);
        value = mode == 1 ? min(value, next) : mode == 2 ? max(value, next) : value + next;
    }
    return mode == 3 ? resolve_average(value, count) : value;
}

#ifdef __METAL_VERSION__
struct parameters {
    int2 offset;
    uint mode;
};
struct vertex_out { float4 position [[position]]; };
struct depth_out { float depth [[depth(any)]]; };
struct stencil_out { uint stencil [[stencil]]; };

[[vertex]] vertex_out ruxn_resolve_vs(uint id [[vertex_id]]) {
    return {float4(id == 1 ? 3.f : -1.f, id == 2 ? 3.f : -1.f, 0.f, 1.f)};
}

#define RESOLVE_ARGS(...) __VA_ARGS__ src [[texture(0)]], constant parameters &p [[buffer(0)]], \
                       float4 position [[position]], uint sample [[sample_id]]
#define VALUE resolve_samples(src, uint2(int2(position.xy) + p.offset), p.mode, sample)

[[fragment]] float4 ruxn_resolve_float(RESOLVE_ARGS(texture2d_ms<float, access::read>)) {
    return VALUE;
}
[[fragment]] int4 ruxn_resolve_sint(RESOLVE_ARGS(texture2d_ms<int, access::read>)) {
    return VALUE;
}
[[fragment]] uint4 ruxn_resolve_uint(RESOLVE_ARGS(texture2d_ms<uint, access::read>)) {
    return VALUE;
}
[[fragment]] depth_out ruxn_resolve_depth(RESOLVE_ARGS(depth2d_ms<float, access::read>)) {
    return {VALUE};
}
[[fragment]] float4 ruxn_resolve_depth_color(RESOLVE_ARGS(depth2d_ms<float, access::read>)) {
    return float4(VALUE, 0.f, 0.f, 1.f);
}
[[fragment]] stencil_out ruxn_resolve_stencil(RESOLVE_ARGS(texture2d_ms<uint, access::read>)) {
    return {VALUE.x};
}
[[fragment]] uint4 ruxn_resolve_stencil_color(RESOLVE_ARGS(texture2d_ms<uint, access::read>)) {
    return uint4(VALUE.x, 0u, 0u, 1u);
}
#endif
