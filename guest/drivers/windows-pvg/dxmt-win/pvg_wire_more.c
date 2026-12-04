/* SPDX-License-Identifier: MIT */
/*
 * See pvg_wire_more.h: a texture over a buffer's memory, and the compute
 * segment's use of a resource.
 */
#include "pvg_wire_more.h"

/* Declared here and not through <string.h>, as pvg_wire.c does. */
void *memcpy(void *destination, const void *source, size_t length);
void *memset(void *destination, int value, size_t length);

enum { OVER_BUFFER_BYTES = 64, DESCRIPTOR_AT = 32 };

static void
put16(uint8_t *at, uint32_t value)
{
   at[0] = (uint8_t)value;
   at[1] = (uint8_t)(value >> 8);
}

static void
put32(uint8_t *at, uint32_t value)
{
   put16(at, value);
   put16(at + 2, value >> 16);
}

static void
put64(uint8_t *at, uint64_t value)
{
   put32(at, (uint32_t)value);
   put32(at + 4, (uint32_t)(value >> 32));
}

/* The texture descriptor, 32 bytes: the same as pvg_wire.c writes for a texture. */
static void
texture_descriptor(uint8_t *at, const struct pvg_wire_texture *texture)
{
   at[0] = (uint8_t)((texture->type & 15) | (texture->gpu_optimized ? 1 << 6 : 0));
   at[1] = (uint8_t)texture->usage;
   put16(at + 2, texture->format);
   put32(at + 4, texture->width);
   put32(at + 8, texture->height);
   put32(at + 12, texture->depth);
   put16(at + 16, texture->levels);
   put16(at + 18, texture->samples);
   put16(at + 20, texture->array_length);
   put16(at + 22, (texture->storage & 15) << 4);
}

size_t
pvg_wire_texture_over_buffer(void *out, size_t size, uint32_t number, uint32_t buffer, uint64_t offset,
                             uint64_t bytes_per_row, const struct pvg_wire_texture *texture)
{
   uint8_t *at = out;

   if (size < OVER_BUFFER_BYTES)
      return 0;
   memset(at, 0, OVER_BUFFER_BYTES);
   put32(at, PVG_WIRE_OP_TEXTURE_OVER_BUFFER);
   put32(at + 4, OVER_BUFFER_BYTES);
   put32(at + 8, number);
   put32(at + 12, buffer);
   put64(at + 16, offset);
   put64(at + 24, bytes_per_row);
   texture_descriptor(at + DESCRIPTOR_AT, texture);
   return OVER_BUFFER_BYTES;
}

enum { COMPUTE_USE_RESOURCE_BYTES = 20 };

void
pvg_wire_compute_use_resource(struct pvg_wire *wire, uint32_t object, uint32_t usage)
{
   uint8_t *at;

   /* As pvg_wire.c's command(): inside a segment, room or a failed writer. */
   if (!wire->open || wire->failed || COMPUTE_USE_RESOURCE_BYTES > wire->size - wire->used) {
      wire->failed = true;
      return;
   }
   at = wire->bytes + wire->used;
   memset(at, 0, COMPUTE_USE_RESOURCE_BYTES);
   wire->used += COMPUTE_USE_RESOURCE_BYTES;
   put32(at, PVG_WIRE_COMPUTE_USE_RESOURCE);
   put32(at + 4, COMPUTE_USE_RESOURCE_BYTES);
   put32(at + 8, 1);
   put32(at + 12, usage);
   put32(at + 16, object);
}

enum {
   CMD_OPCODE_AT = 0,
   CMD_LENGTH_AT = 4,
   CMD_PAYLOAD_AT = 8,
   CMD_U64_BYTES = 16,
   DRAW_INDIRECT_BYTES = 24,
   DRAW_INDEXED_INDIRECT_BYTES = 36,
   DISPATCH_INDIRECT_BYTES = 44,
   DISPATCH_THREADS_BYTES = 56,
   DEPTH_BIAS_BYTES = 20,
   DEPTH_BIAS_AT = 8,
   DEPTH_SLOPE_AT = 12,
   DEPTH_CLAMP_AT = 16,
   VIEWPORTS_HEAD_BYTES = 12,
   VIEWPORT_BYTES = 48,
   SCISSORS_HEAD_BYTES = 16,
   SCISSOR_BYTES = 32,
   DOUBLE_BYTES = 8,
   WORD_BYTES = 8,
};

static void
put_float(uint8_t *at, float value)
{
   uint32_t bits;

   memcpy(&bits, &value, sizeof bits);
   put32(at, bits);
}

static void
put_double(uint8_t *at, double value)
{
   uint64_t bits;

   memcpy(&bits, &value, sizeof bits);
   put64(at, bits);
}

static uint8_t *
render_command(struct pvg_wire *wire, uint32_t opcode, size_t length)
{
   uint8_t *at;

   /* As pvg_wire.c's command(): inside a segment, room or a failed writer. */
   if (!wire->open || wire->failed || length > wire->size - wire->used) {
      wire->failed = true;
      return NULL;
   }
   at = wire->bytes + wire->used;
   memset(at, 0, length);
   wire->used += length;
   put32(at + CMD_OPCODE_AT, opcode);
   put32(at + CMD_LENGTH_AT, (uint32_t)length);
   return at;
}

static void
render_command_u64(struct pvg_wire *wire, uint32_t opcode, uint64_t value)
{
   uint8_t *at = render_command(wire, opcode, CMD_U64_BYTES);

   if (at)
      put64(at + CMD_PAYLOAD_AT, value);
}

void
pvg_wire_set_depth_bias(struct pvg_wire *wire, float bias, float slope_scale, float clamp)
{
   uint8_t *at = render_command(wire, PVG_WIRE_SET_DEPTH_BIAS, DEPTH_BIAS_BYTES);

   if (!at)
      return;
   put_float(at + DEPTH_BIAS_AT, bias);
   put_float(at + DEPTH_SLOPE_AT, slope_scale);
   put_float(at + DEPTH_CLAMP_AT, clamp);
}

void
pvg_wire_set_depth_clip_mode(struct pvg_wire *wire, uint32_t mode)
{
   render_command_u64(wire, PVG_WIRE_SET_DEPTH_CLIP_MODE, mode);
}

void
pvg_wire_set_triangle_fill_mode(struct pvg_wire *wire, uint32_t mode)
{
   render_command_u64(wire, PVG_WIRE_SET_TRIANGLE_FILL_MODE, mode);
}

void
pvg_wire_set_viewports(struct pvg_wire *wire, const double (*viewports)[PVG_WIRE_VIEWPORT_DOUBLES], uint32_t count)
{
   uint8_t *at = render_command(wire, PVG_WIRE_SET_VIEWPORTS, VIEWPORTS_HEAD_BYTES + VIEWPORT_BYTES * count);

   if (!at)
      return;
   put32(at + CMD_PAYLOAD_AT, count);
   for (uint32_t v = 0; v < count; ++v)
      for (unsigned i = 0; i < PVG_WIRE_VIEWPORT_DOUBLES; ++i)
         put_double(at + VIEWPORTS_HEAD_BYTES + VIEWPORT_BYTES * v + DOUBLE_BYTES * i, viewports[v][i]);
}

void
pvg_wire_set_default_raster_samples(struct pvg_wire *wire, uint32_t samples)
{
   uint8_t *at = render_command(wire, 30, 8 + 4);

   if (at)
      put32(at + 8, samples);
}

void
pvg_wire_render_memory_barrier(struct pvg_wire *wire, uint32_t scope, uint32_t after, uint32_t before)
{
   uint8_t *at = render_command(wire, 23, 8 + 4);

   if (!at)
      return;
   put16(at + 8, scope);
   at[10] = (uint8_t)after;
   at[11] = (uint8_t)before;
}

void
pvg_wire_set_tessellation_factor_buffer(struct pvg_wire *wire, uint32_t buffer, uint64_t offset,
                                        uint64_t instance_stride)
{
   uint8_t *at = render_command(wire, 122, 8 + 20);

   if (!at)
      return;
   put32(at + 8, buffer);
   put64(at + 12, offset);
   put64(at + 20, instance_stride);
}

void
pvg_wire_draw_patches(struct pvg_wire *wire, uint32_t control_points, uint64_t start, uint64_t count,
                      uint64_t instances, uint64_t base_instance)
{
   uint8_t *at;

   if (((start | count | instances | base_instance) >> 16) == 0) {
      at = render_command(wire, 13, 8 + 16);
      if (!at)
         return;
      put16(at + 8, (uint32_t)start);
      put16(at + 10, (uint32_t)count);
      /* at + 12: no patch index buffer, at + 16 its offset */
      put16(at + 18, (uint32_t)instances);
      put16(at + 20, (uint32_t)base_instance);
      put16(at + 22, control_points);
   } else {
      at = render_command(wire, 12, 8 + 48);
      if (!at)
         return;
      put64(at + 8, start);
      put64(at + 16, count);
      put64(at + 36, instances);
      put64(at + 44, base_instance);
      put16(at + 52, control_points);
   }
}

void
pvg_wire_draw_patches_indirect(struct pvg_wire *wire, uint32_t control_points, uint32_t buffer, uint64_t offset)
{
   uint8_t *at = render_command(wire, 18, 8 + 28);

   if (!at)
      return;
   /* at + 8: no patch index buffer, at + 16 its offset */
   put32(at + 12, buffer);
   put64(at + 24, offset);
   put32(at + 32, control_points);
}

bool
pvg_wire_draw_indexed_patches(struct pvg_wire *wire, uint32_t control_points, uint64_t start, uint64_t count,
                              uint32_t index_buffer, uint64_t index_offset, uint64_t instances,
                              uint64_t base_instance)
{
   uint8_t *at;

   if ((start | count | index_offset | instances | base_instance) >> 16)
      return false;
   at = render_command(wire, 15, 8 + 24);
   if (!at)
      return true;
   put16(at + 8, (uint32_t)start);
   put16(at + 10, (uint32_t)count);
   put32(at + 18, index_buffer);
   put16(at + 22, (uint32_t)index_offset);
   put16(at + 24, (uint32_t)instances);
   put16(at + 26, (uint32_t)base_instance);
   put16(at + 28, control_points);
   return true;
}

void
pvg_wire_draw_base(struct pvg_wire *wire, uint32_t primitive, uint64_t start, uint64_t count, uint64_t instances,
                   uint64_t base_instance)
{
   uint8_t *at;

   /* Short: four u16 and the primitive; long: four u64 and the primitive. */
   if (((start | count | instances | base_instance) >> 16) == 0) {
      at = render_command(wire, 5, 8 + 12);
      if (!at)
         return;
      put16(at + 8, (uint32_t)start);
      put16(at + 10, (uint32_t)count);
      put16(at + 12, (uint32_t)instances);
      put16(at + 14, (uint32_t)base_instance);
      put16(at + 16, primitive);
   } else {
      at = render_command(wire, 4, 8 + 36);
      if (!at)
         return;
      put64(at + 8, start);
      put64(at + 16, count);
      put64(at + 24, instances);
      put64(at + 32, base_instance);
      put16(at + 40, primitive);
   }
}

void
pvg_wire_draw_indirect(struct pvg_wire *wire, uint32_t primitive, uint32_t buffer, uint64_t offset)
{
   uint8_t *at = render_command(wire, PVG_WIRE_DRAW_INDIRECT, DRAW_INDIRECT_BYTES);

   if (!at)
      return;
   put64(at + 8, offset);
   put32(at + 16, buffer);
   put16(at + 20, primitive);
}

void
pvg_wire_draw_indexed_indirect(struct pvg_wire *wire, uint32_t primitive, uint32_t index_type,
                               uint32_t index_buffer, uint64_t index_offset,
                               uint32_t indirect_buffer, uint64_t indirect_offset)
{
   uint8_t *at = render_command(wire, PVG_WIRE_DRAW_INDEXED_INDIRECT, DRAW_INDEXED_INDIRECT_BYTES);

   if (!at)
      return;
   put16(at + 8, primitive);
   put16(at + 10, index_type);
   put32(at + 12, index_buffer);
   put32(at + 16, indirect_buffer);
   put64(at + 20, index_offset);
   put64(at + 28, indirect_offset);
}

void
pvg_wire_dispatch_indirect(struct pvg_wire *wire, uint32_t buffer, uint64_t offset,
                           const uint64_t threads_per_group[3])
{
   uint8_t *at = render_command(wire, PVG_WIRE_DISPATCH_INDIRECT, DISPATCH_INDIRECT_BYTES);

   if (!at)
      return;
   put64(at + 8, threads_per_group[0]);
   put64(at + 16, threads_per_group[1]);
   put64(at + 24, threads_per_group[2]);
   put64(at + 32, offset);
   put32(at + 40, buffer);
}

void
pvg_wire_dispatch_threads(struct pvg_wire *wire, const uint64_t threads[3],
                          const uint64_t threads_per_group[3])
{
   uint8_t *at = render_command(wire, PVG_WIRE_DISPATCH_THREADS, DISPATCH_THREADS_BYTES);

   if (!at)
      return;
   put64(at + 8, threads[0]);
   put64(at + 16, threads[1]);
   put64(at + 24, threads[2]);
   put64(at + 32, threads_per_group[0]);
   put64(at + 40, threads_per_group[1]);
   put64(at + 48, threads_per_group[2]);
}

void
pvg_wire_set_scissors(struct pvg_wire *wire, const uint64_t (*rects)[PVG_WIRE_SCISSOR_WORDS], uint32_t count)
{
   uint8_t *at = render_command(wire, PVG_WIRE_SET_SCISSORS, SCISSORS_HEAD_BYTES + SCISSOR_BYTES * count);

   if (!at)
      return;
   put64(at + CMD_PAYLOAD_AT, count);
   for (uint32_t r = 0; r < count; ++r)
      for (unsigned i = 0; i < PVG_WIRE_SCISSOR_WORDS; ++i)
         put64(at + SCISSORS_HEAD_BYTES + SCISSOR_BYTES * r + WORD_BYTES * i, rects[r][i]);
}

enum { VISIBILITY_MODE_BYTES = 24, VISIBILITY_OFFSET_AT = 8, VISIBILITY_MODE_AT = 16 };

void
pvg_wire_set_visibility_result_mode(struct pvg_wire *wire, uint32_t mode, uint64_t offset)
{
   uint8_t *at = render_command(wire, PVG_WIRE_SET_VISIBILITY_RESULT_MODE, VISIBILITY_MODE_BYTES);

   if (!at)
      return;
   put64(at + VISIBILITY_OFFSET_AT, offset);
   put16(at + VISIBILITY_MODE_AT, mode);
}
