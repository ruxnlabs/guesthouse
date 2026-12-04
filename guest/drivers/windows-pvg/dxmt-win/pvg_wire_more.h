/* SPDX-License-Identifier: MIT */
/*
 * Calls of the wire library that the pinned copy (win/ruxnpvg/pvg_wire.c)
 * does not have yet. Written in its style and with its types, so that they
 * can be lifted into the shared wire library unchanged: each adds, none
 * changes what an existing call writes.
 */
#ifndef PVG_WIRE_MORE_H
#define PVG_WIRE_MORE_H

#include "pvg_wire.h"

/*
 * A texture over a buffer's memory, kind 8 (PVG_WIRE_KIND_TEXTURE_VIEW),
 * operation 9, 64 bytes: the operation's head, the buffer's number, the
 * offset, the bytes a row and the texture descriptor. The texture reads and writes the
 * buffer's bytes from `offset` on, `bytes_per_row` apart, as Metal's
 * -[MTLBuffer newTextureWithDescriptor:offset:bytesPerRow:] does. It is no
 * resource: the buffer is listed in command 67, the texture stays out.
 *
 *   0  operation 9      4  length 64      8  the texture's number
 *  12  the buffer's number
 *  16  offset, 64 bits                   24  bytes per row, 64 bits
 *  32  the texture descriptor, 32 bytes, as pvg_wire_texture's
 */
#define PVG_WIRE_OP_TEXTURE_OVER_BUFFER 9
size_t pvg_wire_texture_over_buffer(void *out, size_t size, uint32_t number, uint32_t buffer, uint64_t offset,
                                    uint64_t bytes_per_row, const struct pvg_wire_texture *texture);

/*
 * useResource:usage: in a compute segment: command 135, 20 bytes, a count
 * of one, the usage (MTLResourceUsage) and the object's number. A shader
 * that reaches a buffer or texture by address or resource id needs it, as
 * render command 137 in a render segment.
 */
#define PVG_WIRE_COMPUTE_USE_RESOURCE 135
void pvg_wire_compute_use_resource(struct pvg_wire *wire, uint32_t object, uint32_t usage);

/*
 * Additional render-encoder commands emitted from translate.c using PVG wire
 * opcodes that the pinned ruxnpvg/pvg_wire.h does not declare yet.
 */
#define PVG_WIRE_DRAW_INDIRECT 16
#define PVG_WIRE_DRAW_INDEXED_INDIRECT 17
#define PVG_WIRE_SET_DEPTH_BIAS 108
#define PVG_WIRE_SET_DEPTH_CLIP_MODE 109
#define PVG_WIRE_SET_SCISSORS 118
#define PVG_WIRE_SET_TRIANGLE_FILL_MODE 124
#define PVG_WIRE_SET_VIEWPORTS 131
#define PVG_WIRE_SET_VISIBILITY_RESULT_MODE 132
#define PVG_WIRE_DISPATCH_INDIRECT 201
#define PVG_WIRE_DISPATCH_THREADS 202

enum {
	PVG_WIRE_VIEWPORT_DOUBLES = 6,
	PVG_WIRE_SCISSOR_WORDS = 4,
};

void pvg_wire_draw_indirect(struct pvg_wire *wire, uint32_t primitive, uint32_t buffer, uint64_t offset);
/*
 * A draw whose instances count from base_instance: render 5, or 4 when a
 * number does not fit 16 bits, as the serializer's
 * drawPrimitives:vertexStart:vertexCount:instanceCount:baseInstance:
 * writes them (read from its code on the Mac, 2026-12-01).
 */
/*
 * Render 30, right after the pass's command 26: the pass's
 * defaultRasterSampleCount, for a pass with no attachment (read from the
 * serializer's code: written only when the device says it supports a
 * default raster sample count; otherwise the serializer refuses).
 */
void pvg_wire_set_default_raster_samples(struct pvg_wire *wire, uint32_t samples);
/* Render 23: memoryBarrierWithScope:afterStages:beforeStages: (u16 scope,
 * u8 stages after, u8 stages before, as the serializer writes them). */
void pvg_wire_render_memory_barrier(struct pvg_wire *wire, uint32_t scope, uint32_t after, uint32_t before);
/*
 * Tessellation (read from the paravirtual serializer's code and its bytes
 * in the harness's tess scenes, which the device drew like Metal):
 *   render 122  setTessellationFactorBuffer:offset:instanceStride:
 *               u32 buffer, u64 offset, u64 instance stride
 *   render 13   drawPatches, every number below 65536: u16 patch start,
 *               u16 patch count, u32 patch index buffer (0: none), u16
 *               its offset, u16 instances, u16 base instance, u16 control
 *               points; render 12 the same in u64s (u16 control points)
 *   render 15   drawIndexedPatches, short form only: as 13 with the
 *               control point index buffer (u32, unaligned at 10) and its
 *               u16 offset before the instances
 */
void pvg_wire_set_tessellation_factor_buffer(struct pvg_wire *wire, uint32_t buffer, uint64_t offset,
					     uint64_t instance_stride);
void pvg_wire_draw_patches(struct pvg_wire *wire, uint32_t control_points, uint64_t start, uint64_t count,
			   uint64_t instances, uint64_t base_instance);
/* False when a number does not fit the short form (nothing written). */
bool pvg_wire_draw_indexed_patches(struct pvg_wire *wire, uint32_t control_points, uint64_t start, uint64_t count,
				   uint32_t index_buffer, uint64_t index_offset, uint64_t instances,
				   uint64_t base_instance);
/*
 * Render 18, 36 bytes: drawPatches:patchIndexBuffer:patchIndexBufferOffset:
 * indirectBuffer:indirectBufferOffset: (MTLDrawPatchIndirectArguments), as
 * the serializer writes it: u32 patch index buffer (0: none), u32 indirect
 * buffer, u64 patch index offset, u64 indirect offset, u32 control points.
 * Read from the serializer's bytes on the Mac and drawn by the device like
 * Metal (harness scene tess-quad-p1-f4,12-n2-lines-perpatch-ind,
 * 2026-12-01).
 */
void pvg_wire_draw_patches_indirect(struct pvg_wire *wire, uint32_t control_points, uint32_t buffer,
				    uint64_t offset);
void pvg_wire_draw_base(struct pvg_wire *wire, uint32_t primitive, uint64_t start, uint64_t count,
			uint64_t instances, uint64_t base_instance);
void pvg_wire_draw_indexed_indirect(struct pvg_wire *wire, uint32_t primitive, uint32_t index_type,
				    uint32_t index_buffer, uint64_t index_offset,
				    uint32_t indirect_buffer, uint64_t indirect_offset);
void pvg_wire_dispatch_indirect(struct pvg_wire *wire, uint32_t buffer, uint64_t offset,
				const uint64_t threads_per_group[3]);
void pvg_wire_dispatch_threads(struct pvg_wire *wire, const uint64_t threads[3],
			       const uint64_t threads_per_group[3]);
void pvg_wire_set_depth_bias(struct pvg_wire *wire, float bias, float slope_scale, float clamp);
void pvg_wire_set_depth_clip_mode(struct pvg_wire *wire, uint32_t mode);
void pvg_wire_set_triangle_fill_mode(struct pvg_wire *wire, uint32_t mode);
void pvg_wire_set_viewports(struct pvg_wire *wire, const double (*viewports)[PVG_WIRE_VIEWPORT_DOUBLES],
			    uint32_t count);
void pvg_wire_set_scissors(struct pvg_wire *wire, const uint64_t (*rects)[PVG_WIRE_SCISSOR_WORDS],
			   uint32_t count);
/* 132: what the draws after it write into the pass's visibility buffer
 * (MTLVisibilityResultMode), at a byte offset into the buffer's object.
 * As Mesa's bridge writes it (kosmickrisp/bridge/pvg/wire/pvg_wire.c). */
void pvg_wire_set_visibility_result_mode(struct pvg_wire *wire, uint32_t mode, uint64_t offset);

#endif
