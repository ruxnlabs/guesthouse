/* SPDX-License-Identifier: MIT */
/* Command encoder serialization; see pvg_wire.h and pvg_wire_internal.h. */
#include "pvg_wire_internal.h"

/*
 * A segment: its length with the header counted, then a byte for its kind,
 * one that says it goes on from the segment before, and two more.
 */
enum { SEGMENT_RENDER = 0, SEGMENT_COMPUTE = 1, SEGMENT_BLIT = 2 };

static void
begin(struct pvg_wire *wire, unsigned kind)
{
   uint8_t *at;

   /* A segment begun inside another is the caller's mistake. */
   if (wire->open)
      wire->failed = true;
   wire->segment = wire->used;
   at = take(wire, 8);
   if (!at)
      return;
   at[4] = (uint8_t)kind;
   wire->open = true;
}

size_t
pvg_wire_end(struct pvg_wire *wire)
{
   size_t length = wire->used - wire->segment;

   if (wire->failed || !wire->open)
      return 0;
   put32(wire->bytes + wire->segment, (uint32_t)length);
   wire->open = false;
   return length;
}

/* A command: its number, its length with these two words counted, then its fields. */
static uint8_t *
command(struct pvg_wire *wire, uint32_t number, uint32_t length)
{
   uint8_t *at;

   if (!wire->open)
      wire->failed = true;
   at = take(wire, length);
   if (!at)
      return NULL;
   put32(at, number);
   put32(at + 4, length);
   return at;
}

/* A command of one object's number. */
static void
command_ref(struct pvg_wire *wire, uint32_t number, uint32_t object)
{
   uint8_t *at = command(wire, number, 12);

   if (at)
      put32(at + 8, object);
}

/*
 * The commands that bind. Each has a first index and a count, here one,
 * and then its entries: a buffer with an offset, or an object alone.
 */
static void
bind_buffer(struct pvg_wire *wire, uint32_t number, uint32_t index, uint32_t buffer, uint64_t offset)
{
   uint8_t *at = command(wire, number, 28);

   if (!at)
      return;
   put32(at + 8, index);
   put32(at + 12, 1);
   put32(at + 16, buffer);
   put64(at + 20, offset);
}

static void
bind_object(struct pvg_wire *wire, uint32_t number, uint32_t index, uint32_t object)
{
   uint8_t *at = command(wire, number, 20);

   if (!at)
      return;
   put32(at + 8, index);
   put32(at + 12, 1);
   put32(at + 16, object);
}

static void
bind_offset(struct pvg_wire *wire, uint32_t number, uint32_t index, uint64_t offset)
{
   uint8_t *at = command(wire, number, 20);

   if (!at)
      return;
   put32(at + 8, index);
   put64(at + 12, offset);
}

void
pvg_wire_pass_init(struct pvg_wire_pass *pass)
{
   memset(pass, 0, sizeof *pass);
   /* Metal's defaults: a colour attachment is stored, depth and stencil are cleared and not kept. */
   for (unsigned i = 0; i < PVG_WIRE_MOST_COLOURS; ++i) {
      pass->colours[i].store = 1;
      pass->colours[i].clear[3] = 1.0;
   }
   pass->depth.load = pass->stencil.load = 2;
   pass->depth.clear_depth = 1.0;
}

/* What every attachment starts with, 28 bytes. */
static void
attachment(uint8_t *at, const struct pvg_wire_attachment *attachment)
{
   put32(at, attachment->texture);
   put32(at + 4, attachment->resolve_texture);
   put16(at + 8, attachment->level);
   put16(at + 10, attachment->slice);
   put16(at + 12, attachment->depth_plane);
   put16(at + 14, attachment->resolve_level);
   put16(at + 16, attachment->resolve_slice);
   put16(at + 18, attachment->resolve_depth_plane);
   put16(at + 20, attachment->load);
   put16(at + 22, attachment->store);
   put32(at + 24, attachment->store_options);
}

void
pvg_wire_begin_render(struct pvg_wire *wire, const struct pvg_wire_pass *pass)
{
   uint8_t *at;

   begin(wire, SEGMENT_RENDER);
   /* Render command 26, the whole pass: depth, stencil, eight colour attachments, and its size. */
   at = command(wire, 26, 592);
   if (!at)
      return;
   attachment(at + 8, &pass->depth);
   put_double(at + 8 + 28, pass->depth.clear_depth);
   put32(at + 8 + 36, pass->depth.resolve_filter);
   attachment(at + 48, &pass->stencil);
   put32(at + 48 + 28, pass->stencil.clear_stencil);
   put32(at + 48 + 32, pass->stencil.resolve_filter);
   for (unsigned i = 0; i < PVG_WIRE_MOST_COLOURS; ++i) {
      uint8_t *colour = at + 84 + 60 * i;

      attachment(colour, &pass->colours[i]);
      for (unsigned c = 0; c < 4; ++c)
         put_double(colour + 28 + 8 * c, pass->colours[i].clear[c]);
   }
   put32(at + 564, pass->visibility_buffer);
   put64(at + 568, pass->array_length);
   put64(at + 576, pass->width);
   put64(at + 584, pass->height);
}

void
pvg_wire_begin_compute(struct pvg_wire *wire)
{
   begin(wire, SEGMENT_COMPUTE);
}

void
pvg_wire_begin_blit(struct pvg_wire *wire)
{
   begin(wire, SEGMENT_BLIT);
}

void
pvg_wire_set_render_pipeline(struct pvg_wire *wire, uint32_t pipeline)
{
   command_ref(wire, 116, pipeline);
}

void
pvg_wire_set_depth_stencil(struct pvg_wire *wire, uint32_t state)
{
   command_ref(wire, 104, state);
}

void
pvg_wire_set_vertex_buffer(struct pvg_wire *wire, uint32_t index, uint32_t buffer, uint64_t offset)
{
   bind_buffer(wire, 125, index, buffer, offset);
}

void
pvg_wire_set_fragment_buffer(struct pvg_wire *wire, uint32_t index, uint32_t buffer, uint64_t offset)
{
   bind_buffer(wire, 110, index, buffer, offset);
}

void
pvg_wire_set_fragment_texture(struct pvg_wire *wire, uint32_t index, uint32_t texture)
{
   bind_object(wire, 114, index, texture);
}

void
pvg_wire_set_fragment_sampler(struct pvg_wire *wire, uint32_t index, uint32_t sampler)
{
   bind_object(wire, 112, index, sampler);
}

/* The short commands hold their numbers in 16 bits. */
static bool
is_short(uint64_t value)
{
   return value < 65536;
}

void
pvg_wire_draw(struct pvg_wire *wire, uint32_t primitive, uint64_t start, uint64_t count)
{
   uint8_t *at;

   if (is_short(start) && is_short(count)) {
      at = command(wire, 1, 16);
      if (!at)
         return;
      put16(at + 8, primitive);
      put16(at + 12, (uint32_t)start);
      put16(at + 14, (uint32_t)count);
   } else {
      at = command(wire, 0, 28);
      if (!at)
         return;
      put16(at + 8, primitive);
      put64(at + 12, start);
      put64(at + 20, count);
   }
}

void
pvg_wire_draw_indexed(struct pvg_wire *wire, uint32_t primitive, uint64_t count, uint32_t index_type,
                      uint32_t buffer, uint64_t offset)
{
   uint8_t *at;

   if (is_short(count) && is_short(offset)) {
      at = command(wire, 7, 20);
      if (!at)
         return;
      put16(at + 16, (uint32_t)count);
      put16(at + 18, (uint32_t)offset);
   } else {
      at = command(wire, 6, 32);
      if (!at)
         return;
      put64(at + 16, count);
      put64(at + 24, offset);
   }
   put16(at + 8, primitive);
   put16(at + 10, index_type);
   put32(at + 12, buffer);
}

void
pvg_wire_set_compute_pipeline(struct pvg_wire *wire, uint32_t pipeline)
{
   command_ref(wire, 208, pipeline);
}

void
pvg_wire_set_buffer(struct pvg_wire *wire, uint32_t index, uint32_t buffer, uint64_t offset)
{
   bind_buffer(wire, 203, index, buffer, offset);
}

void
pvg_wire_set_buffer_offset(struct pvg_wire *wire, uint32_t index, uint64_t offset)
{
   bind_offset(wire, 207, index, offset);
}

void
pvg_wire_set_texture(struct pvg_wire *wire, uint32_t index, uint32_t texture)
{
   bind_object(wire, 206, index, texture);
}

void
pvg_wire_set_sampler(struct pvg_wire *wire, uint32_t index, uint32_t sampler)
{
   bind_object(wire, 204, index, sampler);
}

void
pvg_wire_dispatch(struct pvg_wire *wire, const uint64_t groups[3], const uint64_t threads_per_group[3])
{
   uint8_t *at = command(wire, 200, 56);

   if (!at)
      return;
   put64s(at + 8, groups);
   put64s(at + 32, threads_per_group);
}

void
pvg_wire_set_stage_in_region(struct pvg_wire *wire, const uint64_t origin[3], const uint64_t size[3])
{
   uint8_t *at = command(wire, 209, 56);

   if (!at)
      return;
   /* The size stands before the origin. */
   put64s(at + 8, size);
   put64s(at + 32, origin);
}

void
pvg_wire_set_threadgroup_memory_length(struct pvg_wire *wire, uint32_t index, uint64_t length)
{
   uint8_t *at = command(wire, 211, 20);

   if (!at)
      return;
   put64(at + 8, length);
   put32(at + 16, index);
}

void
pvg_wire_memory_barrier(struct pvg_wire *wire, uint32_t scope)
{
   uint8_t *at = command(wire, 215, 12);

   if (at)
      put32(at + 8, scope);
}

void
pvg_wire_copy_buffer(struct pvg_wire *wire, uint32_t source, uint64_t source_offset, uint32_t destination,
                     uint64_t destination_offset, uint64_t length)
{
   uint8_t *at = command(wire, 301, 40);

   if (!at)
      return;
   put32(at + 8, source);
   put32(at + 12, destination);
   put64(at + 16, source_offset);
   put64(at + 24, destination_offset);
   put64(at + 32, length);
}

void
pvg_wire_copy_buffer_to_texture(struct pvg_wire *wire, uint32_t buffer, uint64_t offset, uint64_t bytes_per_row,
                                uint64_t bytes_per_image, const uint64_t size[3], uint32_t texture, uint32_t slice,
                                uint32_t level, const uint64_t origin[3])
{
   uint8_t *at = command(wire, 300, 96);

   if (!at)
      return;
   put32(at + 8, buffer);
   put32(at + 12, texture);
   put64(at + 16, offset);
   put64(at + 24, bytes_per_row);
   put64(at + 32, bytes_per_image);
   put64s(at + 40, size);
   put64s(at + 64, origin);
   put16(at + 88, slice);
   put16(at + 90, level);
}

void
pvg_wire_copy_texture_to_buffer(struct pvg_wire *wire, uint32_t texture, uint32_t slice, uint32_t level,
                                const uint64_t origin[3], const uint64_t size[3], uint32_t buffer, uint64_t offset,
                                uint64_t bytes_per_row, uint64_t bytes_per_image)
{
   uint8_t *at = command(wire, 302, 96);

   if (!at)
      return;
   put32(at + 8, texture);
   put32(at + 12, buffer);
   put64s(at + 16, origin);
   put64s(at + 40, size);
   put64(at + 64, offset);
   put64(at + 72, bytes_per_row);
   put64(at + 80, bytes_per_image);
   put16(at + 88, slice);
   put16(at + 90, level);
}

void
pvg_wire_fill_buffer(struct pvg_wire *wire, uint32_t buffer, uint64_t offset, uint64_t length, uint8_t value)
{
   uint8_t *at = command(wire, 306, 32);

   if (!at)
      return;
   put32(at + 8, buffer);
   put64(at + 12, offset);
   put64(at + 20, length);
   at[28] = value;
}

void
pvg_wire_synchronize(struct pvg_wire *wire, uint32_t resource)
{
   command_ref(wire, 314, resource);
}

/* A command of one 64-bit number. */
static void
command_u64(struct pvg_wire *wire, uint32_t number, uint64_t value)
{
   uint8_t *at = command(wire, number, 16);

   if (at)
      put64(at + 8, value);
}

void
pvg_wire_set_vertex_buffer_offset(struct pvg_wire *wire, uint32_t index, uint64_t offset)
{
   bind_offset(wire, 126, index, offset);
}

void
pvg_wire_set_viewport(struct pvg_wire *wire, double x, double y, double width, double height, double near,
                      double far)
{
   const double fields[6] = { x, y, width, height, near, far };
   uint8_t *at = command(wire, 130, 56);

   if (!at)
      return;
   for (unsigned i = 0; i < 6; ++i)
      put_double(at + 8 + 8 * i, fields[i]);
}

void
pvg_wire_set_scissor(struct pvg_wire *wire, uint64_t x, uint64_t y, uint64_t width, uint64_t height)
{
   uint8_t *at = command(wire, 117, 40);

   if (!at)
      return;
   put64(at + 8, x);
   put64(at + 16, y);
   put64(at + 24, width);
   put64(at + 32, height);
}

void
pvg_wire_set_cull_mode(struct pvg_wire *wire, uint32_t mode)
{
   command_u64(wire, 107, mode);
}

void
pvg_wire_set_front_facing(struct pvg_wire *wire, uint32_t winding)
{
   command_u64(wire, 115, winding);
}

void
pvg_wire_copy_texture(struct pvg_wire *wire, uint32_t source, uint32_t source_slice, uint32_t source_level,
                      const uint64_t source_origin[3], const uint64_t size[3], uint32_t destination,
                      uint32_t destination_slice, uint32_t destination_level, const uint64_t destination_origin[3])
{
   uint8_t *at = command(wire, 303, 96);

   if (!at)
      return;
   put32(at + 8, source);
   put32(at + 12, destination);
   put64s(at + 16, source_origin);
   put64s(at + 40, size);
   put64s(at + 64, destination_origin);
   put16(at + 88, source_slice);
   put16(at + 90, source_level);
   put16(at + 92, destination_slice);
   put16(at + 94, destination_level);
}

void
pvg_wire_generate_mipmaps(struct pvg_wire *wire, uint32_t texture)
{
   command_ref(wire, 307, texture);
}

void
pvg_wire_use_resources(struct pvg_wire *wire, const uint32_t *resources, uint32_t count, uint32_t usage,
                       uint32_t stages)
{
   uint8_t *at = command(wire, 137, 16 + 4 * count);

   if (!at)
      return;
   put32(at + 8, count);
   put16(at + 12, usage);
   put16(at + 14, stages);
   for (uint32_t i = 0; i < count; ++i)
      put32(at + 16 + 4 * i, resources[i]);
}

size_t
pvg_wire_texture_view(void *out, size_t size, uint32_t number, uint32_t base, uint32_t format)
{
   uint8_t *at = out;

   if (size < 20)
      return 0;
   memset(at, 0, 20);
   operation(at, OP_TEXTURE_VIEW, 20, number);
   put32(at + 12, base);
   put16(at + 16, format);
   return 20;
}

void
pvg_wire_set_fragment_buffer_offset(struct pvg_wire *wire, uint32_t index, uint64_t offset)
{
   bind_offset(wire, 111, index, offset);
}

void
pvg_wire_set_blend_colour(struct pvg_wire *wire, float red, float green, float blue, float alpha)
{
   uint8_t *at = command(wire, 101, 24);

   if (!at)
      return;
   put_float(at + 8, red);
   put_float(at + 12, green);
   put_float(at + 16, blue);
   put_float(at + 20, alpha);
}

void
pvg_wire_set_stencil_reference(struct pvg_wire *wire, uint32_t front, uint32_t back)
{
   uint8_t *at = command(wire, 119, 16);

   if (!at)
      return;
   put32(at + 8, front);
   put32(at + 12, back);
}

void
pvg_wire_draw_instanced(struct pvg_wire *wire, uint32_t primitive, uint64_t start, uint64_t count,
                        uint64_t instances)
{
   uint8_t *at;

   if (is_short(start) && is_short(count) && is_short(instances)) {
      at = command(wire, 3, 16);
      if (!at)
         return;
      put16(at + 8, (uint32_t)start);
      put16(at + 10, (uint32_t)count);
      put16(at + 12, (uint32_t)instances);
      put16(at + 14, primitive);
   } else {
      at = command(wire, 2, 36);
      if (!at)
         return;
      put64(at + 8, start);
      put64(at + 16, count);
      put64(at + 24, instances);
      put16(at + 32, primitive);
   }
}

void
pvg_wire_draw_indexed_instanced(struct pvg_wire *wire, uint32_t primitive, uint64_t count, uint32_t index_type,
                                uint32_t buffer, uint64_t offset, uint64_t instances)
{
   uint8_t *at;

   if (is_short(count) && is_short(offset) && is_short(instances)) {
      at = command(wire, 9, 24);
      if (!at)
         return;
      put16(at + 16, (uint32_t)count);
      put16(at + 18, (uint32_t)offset);
      put16(at + 20, (uint32_t)instances);
   } else {
      at = command(wire, 8, 40);
      if (!at)
         return;
      put64(at + 16, count);
      put64(at + 24, offset);
      put64(at + 32, instances);
   }
   put16(at + 8, primitive);
   put16(at + 10, index_type);
   put32(at + 12, buffer);
}

void
pvg_wire_draw_indexed_base(struct pvg_wire *wire, uint32_t primitive, uint64_t count, uint32_t index_type,
                           uint32_t buffer, uint64_t offset, uint64_t instances, int64_t base_vertex,
                           uint64_t base_instance)
{
   uint8_t *at;

   /*
    * 28 and 29 are what the serializer writes for a reader of version 8 or
    * later. For an older one it writes 10 and 11, with a base vertex cut to
    * 16 bits whatever its sign.
    */
   if (is_short(count) && is_short(offset) && is_short(instances) && is_short(base_instance) &&
       base_vertex >= -32768 && base_vertex <= 32767) {
      at = command(wire, 29, 28);
      if (!at)
         return;
      put16(at + 16, (uint32_t)offset);
      put16(at + 18, (uint32_t)count);
      put16(at + 20, (uint32_t)instances);
      put16(at + 22, (uint32_t)base_vertex);
      put16(at + 24, (uint32_t)base_instance);
   } else {
      at = command(wire, 28, 56);
      if (!at)
         return;
      put64(at + 16, offset);
      put64(at + 24, count);
      put64(at + 32, instances);
      put64(at + 40, (uint64_t)base_vertex);
      put64(at + 48, base_instance);
   }
   put16(at + 8, primitive);
   put16(at + 10, index_type);
   put32(at + 12, buffer);
}

size_t
pvg_wire_texture_view_range(void *out, size_t size, uint32_t number, uint32_t base, uint32_t format, uint32_t type,
                            uint64_t first_level, uint64_t levels, uint64_t first_slice, uint64_t slices,
                            const uint8_t *swizzle)
{
   size_t length = swizzle ? 56 : 52;
   uint8_t *at = out;

   if (size < length)
      return 0;
   memset(at, 0, length);
   operation(at, swizzle ? OP_TEXTURE_VIEW_SWIZZLE : OP_TEXTURE_VIEW_RANGE, (uint32_t)length, number);
   put32(at + 12, base);
   put16(at + 16, format);
   put16(at + 18, type);
   put64(at + 20, first_level);
   put64(at + 28, levels);
   put64(at + 36, first_slice);
   put64(at + 44, slices);
   /*
    * Red, green, blue, alpha: what the serializer writes for a reader of
    * version 9 or later, and how the helper reads them. For an older reader
    * it writes green and blue the other way round.
    */
   if (swizzle)
      memcpy(at + 52, swizzle, 4);
   return length;
}
