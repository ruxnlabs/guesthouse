// SPDX-License-Identifier: MIT
//
// winemetal over ruxnpvg: Metal heaps (MTLHeap) and placed buffers/textures
// for D3D12 CreateHeap / CreatePlacedResource.

#include "wm_internal.h"

#define HEAP_BUFFER_ALIGN 4096u

static ULONG64 align_up_u64(ULONG64 v, ULONG64 a)
{
	return (v + a - 1) & ~(a - 1);
}

void wm_heap_detach(obj_handle_t heap_h, obj_handle_t child_h)
{
	struct object *heap;
	unsigned i;

	heap = get(heap_h, K_HEAP);
	if (!heap)
		return;
	for (i = 0; i < heap->u.heap.child_count; i++) {
		if (heap->u.heap.children[i] == child_h) {
			heap->u.heap.children[i] = heap->u.heap.children[--heap->u.heap.child_count];
			return;
		}
	}
}

static void heap_attach(struct object *heap, obj_handle_t child_h)
{
	obj_handle_t *more;

	if (heap->u.heap.child_count == heap->u.heap.child_room) {
		unsigned room = heap->u.heap.child_room ? heap->u.heap.child_room * 2 : 16;

		more = realloc(heap->u.heap.children, room * sizeof(*more));
		if (!more)
			return;
		heap->u.heap.children = more;
		heap->u.heap.child_room = room;
	}
	heap->u.heap.children[heap->u.heap.child_count++] = child_h;
}

void wm_heap_destroy(struct object *o)
{
	free(o->u.heap.children);
	o->u.heap.children = NULL;
	o->u.heap.child_count = o->u.heap.child_room = 0;
	wm_give_back(&o->u.heap.given);
	o->u.heap.memory.chunk = NULL;
}

struct WMTSizeAndAlign MTLDevice_heapBufferSizeAndAlign(obj_handle_t dev, uint64_t length,
						       enum WMTResourceOptions options)
{
	struct WMTSizeAndAlign sa;
	ULONG64 aligned;

	CALLED();
	(void)dev;
	if (wm_kosm_on)
		return wm_kosm_heap_buf_size_align(length, options);
	(void)options;
	aligned = align_up_u64(length ? length : 256, 256);
	sa.size = aligned > 0xffffffffULL ? 0xffffffffu : (uint32_t)aligned;
	sa.align = HEAP_BUFFER_ALIGN;
	return sa;
}

struct WMTSizeAndAlign MTLDevice_heapTextureSizeAndAlign(obj_handle_t dev, struct WMTTextureInfo *info)
{
	static UCHAR description[PVG_WIRE_MOST_DESCRIPTION];
	struct pvg_wire_texture texture;
	struct WMTSizeAndAlign sa = { 0, PAGE };
	uint64_t bytes = 0;

	CALLED();
	(void)dev;
	if (wm_kosm_on)
		return wm_kosm_heap_tex_size_align(info);
	if (!info || !wm_device_texture(info, &texture))
		return sa;
	if (!wm_texture_describe(description, sizeof(description), 1, &texture, info->pixel_format, &bytes))
		bytes = PAGE;
	bytes = align_up_u64(bytes, PAGE);
	sa.size = bytes > 0xffffffffULL ? 0xffffffffu : (uint32_t)bytes;
	sa.align = PAGE;
	return sa;
}

// The GPU address a heap starts at: Direct3D 12 places resources at
// offsets that are multiples of 64 KiB (4 MiB for multisampled ones) and
// gives a buffer's address as the heap's plus its offset, so the heap's
// own address has to be a multiple of that too (r141: the runtime refused
// a placement at heap offset 32768 an engine derived from our address).
// The host's addresses of buffer objects are only 32 KiB apart (measured:
// chunk lines of runs r121 to r128, e.g. 0x10000518000). A heap bigger
// than a chunk gets 4 MiB, a smaller one 64 KiB (the alignment Direct3D
// asked for is not passed down).
static bool allocate_heap(ULONG64 size, struct memory *given, struct memory *heap)
{
	if (!allocate_aligned(size, WM_USE_HEAP, size > CHUNK_BYTES ? (4ull << 20) : (64ull << 10), given))
		return false;
	// A heap reads zero when it is made (Direct3D 12), also over a range
	// used before: zeroed here once.
	if (!given->zeroed) {
		memset(address(given), 0, given->length);
		given->zeroed = true;
	}
	*heap = *given;
	return true;
}

obj_handle_t MTLDevice_newHeap(obj_handle_t dev, const struct WMTHeapInfo *info)
{
	struct memory m, given;
	obj_handle_t h = 0;
	ULONG64 size;

	CALLED();
	(void)dev;
	if (!info)
		return 0;
	if (wm_kosm_on) {
		EnterCriticalSection(&lock);
		h = wm_kosm_new_heap(info);
		LeaveCriticalSection(&lock);
		return h;
	}
	size = info->size ? info->size : PAGE;
	EnterCriticalSection(&lock);
	if (allocate_heap(size, &given, &m)) {
		h = new_object(K_HEAP);
		if (h) {
			objects[h].u.heap.memory = m;
			objects[h].u.heap.given = given;
			objects[h].u.heap.number = m.chunk->number;
			objects[h].u.heap.gpu_address = m.chunk->gpu_address + m.offset;
		} else {
			wm_give_back(&given);
		}
	}
	LeaveCriticalSection(&lock);
	if (!h)
		pvg_log("FAILED: newHeap of %llu bytes", (unsigned long long)size);
	return h;
}

obj_handle_t MTLHeap_newBuffer(obj_handle_t heap_h, struct WMTBufferInfo *info, uint64_t offset)
{
	struct object *heap;
	struct memory m;
	obj_handle_t h = 0;

	CALLED();
	if (!info)
		return 0;
	if (wm_kosm_on) {
		EnterCriticalSection(&lock);
		h = wm_kosm_heap_new_buffer(heap_h, info, offset);
		LeaveCriticalSection(&lock);
		return h;
	}
	EnterCriticalSection(&lock);
	heap = get(heap_h, K_HEAP);
	if (heap && offset + info->length <= heap->u.heap.memory.chunk->size - heap->u.heap.memory.offset) {
		m = heap->u.heap.memory;
		m.offset += offset;
		m.length = info->length;
		h = new_object(K_BUFFER);
		if (h) {
			objects[h].u.buffer.memory = m;
			objects[h].u.buffer.number = heap->u.heap.number;
			if (m.zeroed) {
				objects[h].u.buffer.fresh = 1;
				InterlockedIncrement(&fresh_buffer_count);
			}
			objects[h].u.buffer.over = heap_h;
			objects[heap_h].references++;
			WMT_MEMPTR_SET(info->memory, address(&m));
			info->gpu_address = m.chunk->gpu_address + m.offset;
		}
	}
	LeaveCriticalSection(&lock);
	if (!h)
		pvg_log("FAILED: MTLHeap_newBuffer len=%llu offset=%llu",
			(unsigned long long)info->length, (unsigned long long)offset);
	return h;
}

obj_handle_t MTLHeap_newTexture(obj_handle_t heap_h, struct WMTTextureInfo *info, uint64_t offset)
{
	static UCHAR description[PVG_WIRE_MOST_DESCRIPTION];
	struct pvg_wire_texture texture;
	struct object *heap;
	struct memory m;
	obj_handle_t h = 0;
	uint64_t bytes = 0, id = 0;
	uint32_t number = 0, view_num = 0;
	size_t length;
	bool on_heap = false;
	bool split;

	CALLED();
	if (wm_kosm_on) {
		if (!info)
			return 0;
		EnterCriticalSection(&lock);
		h = wm_kosm_heap_new_texture(heap_h, info, offset);
		LeaveCriticalSection(&lock);
		return h;
	}
	if (!info || !wm_device_texture(info, &texture))
		return 0;
	split = info->pixel_format == WMTPixelFormatDepth32Float_Stencil8;
	EnterCriticalSection(&lock);
	heap = get(heap_h, K_HEAP);
	number = wm_take_number();
	length = number ? wm_texture_describe(description, sizeof(description), number, &texture,
					      info->pixel_format, &bytes) : 0;
	if (heap && number && length) {
		if (((heap->u.heap.memory.offset + offset) & (PAGE - 1)) == 0 &&
		    offset + bytes <= heap->u.heap.memory.length) {
			m = heap->u.heap.memory;
			m.offset += offset;
			m.length = bytes;
			on_heap = true;
		} else {
			/* Sub-page offsets (4 KiB small alignment) allocate separate pages so
			 * object_create still satisfies the host 16 KiB page-alignment rule. */
			if (!allocate(bytes, WM_USE_TEXTURE, &m))
				goto out;
			on_heap = false;
		}
		if (wm_texture_memory_zero(&m) &&
		    create_object(number, RUXNPVG_OBJECT_TEXTURE, &m, 0,
				  description + PVG_WIRE_HEAD_TEXTURE,
				  (ULONG)(length - PVG_WIRE_HEAD_TEXTURE))) {
			if (((info->usage & (WMTTextureUsageShaderRead | WMTTextureUsageShaderWrite)) ||
			     info->type == WMTTextureTypeCubeArray) &&
			    !wm_place(number, WM_PLACE_LISTED, 0, &id))
				pvg_log("FAILED: placement of heap texture %u", number);
			if (info->type == WMTTextureTypeCubeArray)
				view_num = wm_cube_array_view(number, &texture, &id);
			h = new_object(K_TEXTURE);
			if (h) {
				objects[h].u.texture.memory = m;
				objects[h].u.texture.number = number;
				objects[h].u.texture.view_number = view_num;
				objects[h].u.texture.resource_id = id;
				objects[h].u.texture.info = *info;
				objects[h].u.texture.info.pixel_format = wm_base_format(info->pixel_format);
				objects[h].u.texture.device_levels = (uint16_t)texture.levels;
				objects[h].u.texture.on_heap = on_heap;
				if (on_heap) {
					objects[h].u.texture.over = heap_h;
					objects[heap_h].references++;
					heap_attach(heap, h);
				}
				info->gpu_resource_id = id;
				if (split && !wm_stencil_half(&texture,
							      &objects[h].u.texture.stencil_number,
							      &objects[h].u.texture.stencil_memory))
					pvg_log("FAILED: stencil half of heap texture %ux%u",
						info->width, info->height);
			}
		} else if (!on_heap) {
			wm_give_back(&m);
		}
	}
out:
	LeaveCriticalSection(&lock);
	if (!h)
		pvg_log("FAILED: MTLHeap_newTexture %ux%u offset=%llu",
			info->width, info->height, (unsigned long long)offset);
	return h;
}
