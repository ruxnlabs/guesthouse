// SPDX-License-Identifier: GPL-2.0
/*
 * A task's objects: what a program has the host's Metal make, by a
 * description the driver heads with what it may name, and takes out again.
 * The task they live in is pvg_task.c's.
 *
 * The interface is ../uapi/pvg_drm.h
 */

#include <linux/bitmap.h>
#include <linux/mm.h>
#include <linux/overflow.h>
#include <linux/slab.h>
#include <linux/string.h>
#include <linux/uaccess.h>
#include <linux/unaligned.h>

#include <drm/drm_drv.h>
#include <drm/drm_file.h>
#include <drm/drm_gem.h>

#include "pvg_task.h"

/*
 * Operation 9 of the serializer, a texture over a buffer: 64 bytes, the
 * buffer's object number at byte 12, the offset in it at 16 and a row's
 * length at 24, 64 bits each, the texture's descriptor from 32. Not in
 * ruxnpvg_proto.h, so it is the driver's own name.
 */
#define PVG_OP_TEXTURE_BUFFER		9
#define PVG_OP_TEXTURE_BUFFER_BYTES	64u
#define PVG_OP_TEXTURE_BUFFER_OFFSET	16
#define PVG_OP_TEXTURE_BUFFER_ROW	24
/* The descriptor's words, from its start at byte 32. */
#define PVG_TEXTURE_DESC		32
#define PVG_TEXTURE_DESC_FORMAT		(PVG_TEXTURE_DESC + 2)
#define PVG_TEXTURE_DESC_WIDTH		(PVG_TEXTURE_DESC + 4)
#define PVG_TEXTURE_DESC_HEIGHT		(PVG_TEXTURE_DESC + 8)
#define PVG_TEXTURE_DESC_DEPTH		(PVG_TEXTURE_DESC + 12)
#define PVG_TEXTURE_DESC_LEVELS		(PVG_TEXTURE_DESC + 16)
#define PVG_TEXTURE_DESC_SAMPLES	(PVG_TEXTURE_DESC + 18)
#define PVG_TEXTURE_DESC_ARRAY		(PVG_TEXTURE_DESC + 20)
/* Metal's MTLTextureType, and its alignment for textures over buffers here. */
#define PVG_TEXTURE_TYPE_2D		2
#define PVG_TEXTURE_TYPE_BUFFER		9
#define PVG_TEXTURE_LINEAR_ALIGN	16
#define PVG_TEXTURE_MAX_SIDE		16384

/* Room for a description, as its first piece; the pages come as needed. */
static int pvg_description_alloc(struct pvg_task *task, u32 bytes, u32 *slots)
{
	unsigned long slot;
	u32 page, last;

	*slots = DIV_ROUND_UP(bytes, RUXNPVG_DESCRIPTION_SLOT);
	slot = bitmap_find_next_zero_area(task->description_slots,
					  task->scale * PVG_DESCRIPTION_SLOTS, 0, *slots, 0);
	if (slot >= task->scale * PVG_DESCRIPTION_SLOTS)
		return -ENOSPC;

	last = ((slot + *slots) * RUXNPVG_DESCRIPTION_SLOT - 1) >> RUXNPVG_PAGE_SHIFT;
	for (page = slot * RUXNPVG_DESCRIPTION_SLOT >> RUXNPVG_PAGE_SHIFT; page <= last; page++) {
		struct page *memory = task->description_pages[page];

		if (memory)
			continue;
		memory = pvg_alloc_pages(task->pvg, PVG_PAGE_SIZE);
		if (!memory)
			return -ENOMEM;
		if (pvg_task_enter(task, task->scale * RUXNPVG_TASK_DESCRIPTIONS_PAGE + page,
				   memory, false)) {
			pvg_free_pages(memory, PVG_PAGE_SIZE);
			return -ENOMEM;
		}
		task->description_pages[page] = memory;
	}
	bitmap_set(task->description_slots, slot, *slots);
	return slot;
}

static void pvg_description_write(struct pvg_task *task, u32 slot,
				  const void *data, u32 bytes)
{
	u32 at = slot * RUXNPVG_DESCRIPTION_SLOT;

	while (bytes) {
		u32 in_page = at & (PVG_PAGE_SIZE - 1);
		u32 chunk = min_t(u32, bytes, PVG_PAGE_SIZE - in_page);

		memcpy(page_address(task->description_pages[at >> RUXNPVG_PAGE_SHIFT]) + in_page,
		       data, chunk);
		data += chunk;
		at += chunk;
		bytes -= chunk;
	}
}

static __le32 *pvg_object_entry(struct pvg_task *task, u32 id)
{
	return (__le32 *)page_address(task->objects_pages) + id * PVG_OBJECT_WORDS;
}

/* An entry without a kind is no object; the host reads it no more. */
void pvg_object_clear_entry(struct pvg_task *task, u32 id)
{
	__le32 *entry = pvg_object_entry(task, id);

	WRITE_ONCE(entry[0], 0);
	WRITE_ONCE(entry[1], 0);
	WRITE_ONCE(entry[2], 0);
}

/* Gives up what the object holds. The number is free after. */
void pvg_object_release(struct pvg_task *task, struct pvg_object *object)
{
	lockdep_assert_held(&task->lock);
	if (object->placement)
		pvg_placement_put(object->placement);
	/* The last hold on a surface unmaps it, which the task had to let first. */
	if (object->surface) {
		drm_gem_object_put(object->surface);
		task->surfaces--;
	}
	/* objects-full is noted again once the task has come well below it. */
	if (--task->objects_in_use < pvg_task_objects(task) - pvg_task_max_objects(task) / 16)
		task->objects_full = false;
	if (object->slots)
		bitmap_clear(task->description_slots, object->slot, object->slots);
	/* A view lets go of its texture; at the file's end that may be gone already. */
	if (object->base && task->objects[object->base].kind)
		task->objects[object->base].views--;
	memset(object, 0, sizeof(*object));
}

/* An operation of the serializer's starts with its number, its length and the object's number. */
static bool pvg_tail_is_operation(const u8 *tail, u32 bytes, u32 id)
{
	return bytes >= 12 && !(bytes % 4) &&
	       get_unaligned_le32(tail + 4) == bytes &&
	       get_unaligned_le32(tail + 8) == id;
}

/*
 * The bytes of a pixel of Metal's MTLPixelFormat, for the ordinary formats a
 * texture over a buffer may have; 0 for any other (compressed, packed 24- and
 * 48-bit, depth and stencil, YUV, extended range). The numbers are those of
 * Metal's public header MTLPixelFormat.h.
 */
static u32 pvg_pixel_bytes(u32 format)
{
	switch (format) {
	case 1:					/* A8Unorm */
	case 10 ... 14:				/* R8 */
		return 1;
	case 20: case 22 ... 25:		/* R16 */
	case 30 ... 34:				/* RG8 */
	case 40 ... 43:				/* B5G6R5, A1BGR5, ABGR4, BGR5A1 */
		return 2;
	case 53 ... 55:				/* R32 */
	case 60: case 62 ... 65:		/* RG16 */
	case 70 ... 74:				/* RGBA8 */
	case 80: case 81:			/* BGRA8 */
	case 90 ... 94:				/* RGB10A2, RG11B10F, RGB9E5, BGR10A2 */
		return 4;
	case 103 ... 105:			/* RG32 */
	case 110: case 112 ... 115:		/* RGBA16 */
		return 8;
	case 123 ... 125:			/* RGBA32 */
		return 16;
	default:
		return 0;
	}
}

/*
 * Operation 9: whether the texture it describes lies inside the buffer it
 * names, the object at byte 12, which has to be of kind 1. A 2D texture or
 * a texture buffer of one level, one sample, one slice, of a format whose
 * pixel the kernel knows, its rows at least as long as its width and the
 * last of them ending inside the buffer.
 */
static bool pvg_texture_buffer_fits(struct pvg_task *task, const u8 *tail, u32 id,
				    u32 *buffer_id)
{
	struct pvg_object *buffer;
	u32 type = tail[PVG_TEXTURE_DESC] & 15;
	u32 pixel = pvg_pixel_bytes(get_unaligned_le16(tail + PVG_TEXTURE_DESC_FORMAT));
	u32 width = get_unaligned_le32(tail + PVG_TEXTURE_DESC_WIDTH);
	u32 height = get_unaligned_le32(tail + PVG_TEXTURE_DESC_HEIGHT);
	u64 offset = get_unaligned_le64(tail + PVG_OP_TEXTURE_BUFFER_OFFSET);
	u64 row = get_unaligned_le64(tail + PVG_OP_TEXTURE_BUFFER_ROW);
	u64 end;

	*buffer_id = get_unaligned_le32(tail + RUXNPVG_OP_VIEW_BASE);
	buffer = *buffer_id != id ? pvg_task_object(task, *buffer_id) : NULL;
	if (!buffer || buffer->kind != PVG_OBJECT_BUFFER)
		return false;
	if (!pixel || !width || !height ||
	    get_unaligned_le32(tail + PVG_TEXTURE_DESC_DEPTH) != 1 ||
	    get_unaligned_le16(tail + PVG_TEXTURE_DESC_LEVELS) != 1 ||
	    get_unaligned_le16(tail + PVG_TEXTURE_DESC_SAMPLES) != 1 ||
	    get_unaligned_le16(tail + PVG_TEXTURE_DESC_ARRAY) != 1 ||
	    offset % PVG_TEXTURE_LINEAR_ALIGN)
		return false;
	switch (type) {
	case PVG_TEXTURE_TYPE_2D:
		if (width > PVG_TEXTURE_MAX_SIDE || height > PVG_TEXTURE_MAX_SIDE ||
		    row % PVG_TEXTURE_LINEAR_ALIGN)
			return false;
		break;
	case PVG_TEXTURE_TYPE_BUFFER:
		if (height != 1)
			return false;
		break;
	default:
		return false;
	}
	/* The last row starts height - 1 rows on and is width pixels long. */
	if (row < (u64)width * pixel ||
	    check_mul_overflow(row, (u64)(height - 1), &end) ||
	    check_add_overflow(end, (u64)width * pixel, &end) ||
	    check_add_overflow(end, offset, &end))
		return false;
	return end <= buffer->size;
}

int pvg_object_create_ioctl(struct drm_device *drm, void *data,
			    struct drm_file *file)
{
	struct pvg_device *pvg = to_pvg(drm);
	struct drm_pvg_object_create *args = data;
	struct drm_gem_object *held = NULL, *surface_obj = NULL;
	struct pvg_placement *placement = NULL;
	struct pvg_surface *surface;
	struct pvg_object *object;
	struct pvg_task *task;
	u8 head[RUXNPVG_MAX_HEAD] = {};
	u32 head_bytes = 0, bytes, slots, page;
	u16 delete_op = 0;
	u32 view_base = 0;
	u64 buffer_bytes = 0;
	u8 *tail = NULL, *description = NULL;
	u64 address;
	__le32 *entry;
	int slot, idx, ret;

	if (args->pad || !args->id ||
	    args->data_size > RUXNPVG_MAX_DESCRIPTION - RUXNPVG_MAX_HEAD)
		return -EINVAL;
	if (args->data_size) {
		tail = memdup_user(u64_to_user_ptr(args->data), args->data_size);
		if (IS_ERR(tail))
			return PTR_ERR(tail);
	}

	task = pvg_file_task(file);
	if (IS_ERR(task)) {
		kfree(tail);
		return PTR_ERR(task);
	}

	mutex_lock(&task->lock);
	if (args->id >= pvg_task_max_objects(task)) {
		ret = -EINVAL;
		goto out;
	}
	object = &task->objects[args->id];
	/* delete_nowait: the number of an object whose DELETE has no stamp yet. */
	if (object->kind && object->deleting)
		pvg_task_wait_number(task, args->id);
	if (object->kind) {
		ret = -EEXIST;
		goto out;
	}

	ret = -EINVAL;
	switch (args->kind) {
	case PVG_OBJECT_BUFFER:
		/* The length, the task's page the memory starts at, a byte of flags. */
		if (args->data_size || (args->flags & ~PVG_BUFFER_PRIVATE) ||
		    (args->offset & (PVG_PAGE_SIZE - 1)))
			goto out;
		placement = pvg_task_memory(task, file, args->handle, args->offset,
					    args->size, &held);
		if (IS_ERR(placement))
			break;
		page = placement->node.start + (args->offset >> RUXNPVG_PAGE_SHIFT);
		put_unaligned_le64(args->size, head);
		put_unaligned_le32(page, head + 8);
		head[12] = args->flags;
		head_bytes = 16;
		buffer_bytes = args->size;
		break;
	case PVG_OBJECT_TEXTURE:
		/* The length and the task's page of the memory it is loaded from. */
		if (!args->data_size || args->flags ||
		    (args->offset & (PVG_PAGE_SIZE - 1)) ||
		    (args->size & (PVG_PAGE_SIZE - 1)))
			goto out;
		placement = pvg_task_memory(task, file, args->handle, args->offset,
					    args->size, &held);
		if (IS_ERR(placement))
			break;
		page = placement->node.start + (args->offset >> RUXNPVG_PAGE_SHIFT);
		put_unaligned_le64(args->size, head);
		put_unaligned_le32(page, head + 8);
		head_bytes = 12;
		break;
	case PVG_OBJECT_FUNCTION:
		/* Where its library lies in the task, and the library's length. */
		if (args->flags || args->size > U32_MAX ||
		    !pvg_tail_is_operation(tail, args->data_size, args->id) ||
		    get_unaligned_le32(tail) != RUXNPVG_OP_FUNCTION)
			goto out;
		delete_op = RUXNPVG_OP_DELETE_FUNCTION;
		placement = pvg_task_memory(task, file, args->handle, args->offset,
					    args->size, &held);
		if (IS_ERR(placement))
			break;
		address = ((u64)placement->node.start << RUXNPVG_PAGE_SHIFT) + args->offset;
		put_unaligned_le64(address, head);
		put_unaligned_le32(args->size, head + 8);
		head_bytes = 12;
		break;
	case PVG_OBJECT_STATE:
		if (args->handle || args->flags || args->offset || args->size ||
		    !pvg_tail_is_operation(tail, args->data_size, args->id))
			goto out;
		/* What it is decides what deletes it. */
		switch (get_unaligned_le32(tail)) {
		case RUXNPVG_OP_SAMPLER:
			delete_op = RUXNPVG_OP_DELETE_SAMPLER;
			break;
		case RUXNPVG_OP_DEPTH_STENCIL:
			delete_op = RUXNPVG_OP_DELETE_DEPTH_STENCIL;
			break;
		case RUXNPVG_OP_COMPUTE_PIPELINE:
			delete_op = RUXNPVG_OP_DELETE_COMPUTE_PIPELINE;
			break;
		case RUXNPVG_OP_RENDER_PIPELINE:
			delete_op = RUXNPVG_OP_DELETE_RENDER_PIPELINE;
			break;
		default:
			goto out;
		}
		break;
	case PVG_OBJECT_TEXTURE_VIEW: {
		struct pvg_object *base;
		u32 op, op_bytes;

		/* No head: one operation that names the view and its texture. */
		if (args->handle || args->flags || args->offset || args->size ||
		    !pvg_tail_is_operation(tail, args->data_size, args->id))
			goto out;
		op = get_unaligned_le32(tail);
		op_bytes = op == RUXNPVG_OP_TEXTURE_VIEW ? 20 :
			   op == RUXNPVG_OP_TEXTURE_VIEW_RANGE ? 52 :
			   op == RUXNPVG_OP_TEXTURE_VIEW_SWIZZLE ? 56 :
			   op == PVG_OP_TEXTURE_BUFFER ? PVG_OP_TEXTURE_BUFFER_BYTES : 0;
		if (!op_bytes || args->data_size != op_bytes)
			goto out;
		/* A texture over a buffer: it holds the buffer as a view its texture. */
		if (op == PVG_OP_TEXTURE_BUFFER) {
			if (!pvg_texture_buffer_fits(task, tail, args->id, &view_base))
				goto out;
			break;
		}
		view_base = get_unaligned_le32(tail + RUXNPVG_OP_VIEW_BASE);
		base = view_base != args->id ? pvg_task_object(task, view_base) : NULL;
		if (!base || (base->kind != PVG_OBJECT_TEXTURE &&
			      base->kind != PVG_OBJECT_SURFACE_TEXTURE))
			goto out;
		break;
	}
	case PVG_OBJECT_SURFACE_TEXTURE:
		/* The mapping's id, which the surface gets here if it has none. */
		if (args->flags || args->offset || args->size ||
		    args->data_size != RUXNPVG_OP_SURFACE_TEXTURE_BYTES ||
		    !pvg_tail_is_operation(tail, args->data_size, args->id) ||
		    get_unaligned_le32(tail) != RUXNPVG_OP_SURFACE_TEXTURE)
			goto out;
		surface_obj = drm_gem_object_lookup(file, args->handle);
		if (!surface_obj) {
			ret = -ENOENT;
			goto out;
		}
		surface = pvg_gem_surface(surface_obj);
		/*
		 * As high as the surface and as wide, or up to three pixels
		 * narrower (PVG_FEATURE_SURFACE_TEXTURE_WIDTH): the host maps
		 * only a surface whose rows are width * 4 apart and Metal takes
		 * only rows of a multiple of 16 bytes, so a picture of another
		 * width lies in a wider surface, and its texture has to be as
		 * wide as the picture for a shader's coordinates to count in
		 * the picture's width.
		 */
		if (!surface ||
		    get_unaligned_le32(tail + RUXNPVG_OP_SURFACE_TEXTURE_WIDTH) > surface->width ||
		    get_unaligned_le32(tail + RUXNPVG_OP_SURFACE_TEXTURE_WIDTH) + 3 < surface->width ||
		    get_unaligned_le32(tail + RUXNPVG_OP_SURFACE_TEXTURE_HEIGHT) != surface->height)
			goto out;
		if (!drm_dev_enter(drm, &idx)) {
			ret = -ENODEV;
			goto out;
		}
		ret = pvg_surface_map(pvg, surface);
		drm_dev_exit(idx);
		if (ret)
			goto out;
		put_unaligned_le64(surface->id, head);
		head_bytes = 8;
		break;
	default:
		goto out;
	}
	if (IS_ERR(placement)) {
		ret = PTR_ERR(placement);
		placement = NULL;
		goto out;
	}

	bytes = head_bytes + args->data_size;
	description = kmalloc(bytes, GFP_KERNEL);
	if (!description) {
		ret = -ENOMEM;
		goto out;
	}
	memcpy(description, head, head_bytes);
	if (args->data_size)
		memcpy(description + head_bytes, tail, args->data_size);

	slot = pvg_description_alloc(task, bytes, &slots);
	if (slot < 0) {
		ret = slot;
		goto out;
	}
	pvg_description_write(task, slot, description, bytes);

	object->kind = args->kind;
	object->delete_op = delete_op;
	object->slot = slot;
	object->slots = slots;
	if (placement) {
		placement->refs++;
		object->placement = placement;
	}
	object->surface = surface_obj;
	if (surface_obj)
		task->surfaces++;
	surface_obj = NULL;
	object->base = view_base;
	object->views = 0;
	object->size = buffer_bytes;
	if (view_base)
		task->objects[view_base].views++;

	/* The kind is written last: an entry without one is no object. */
	address = ((u64)task->scale * RUXNPVG_TASK_DESCRIPTIONS_PAGE << RUXNPVG_PAGE_SHIFT) +
		  (u64)slot * RUXNPVG_DESCRIPTION_SLOT;
	entry = pvg_object_entry(task, args->id);
	WRITE_ONCE(entry[1], cpu_to_le32(lower_32_bits(address)));
	WRITE_ONCE(entry[2], cpu_to_le32(upper_32_bits(address)));
	WRITE_ONCE(entry[0], cpu_to_le32(args->kind | bytes << 8));
	ret = 0;

	task->objects_in_use++;
	task->objects_most = max(task->objects_most, task->objects_in_use);
	if (task->objects_in_use >= pvg_task_objects(task) && !task->objects_full) {
		task->objects_full = true;
		pvg_task_report(task, PVG_OBJECTS_FULL, task->objects_in_use,
				pvg_task_objects(task), 0,
				"every one of its %u object numbers is in use\n",
				pvg_task_objects(task));
	}
out:
	if (ret)
		pvg_task_report(task, PVG_OBJECT_REFUSED, args->id, args->kind, ret,
				"object %u of kind %u not made: %d\n", args->id, args->kind, ret);
	mutex_unlock(&task->lock);
	if (held)
		drm_gem_object_put(held);
	if (surface_obj)
		drm_gem_object_put(surface_obj);
	kfree(description);
	kfree(tail);
	return ret;
}

struct pvg_object *pvg_task_object(struct pvg_task *task, u32 id)
{
	struct pvg_object *object;

	if (!id || id >= pvg_task_max_objects(task))
		return NULL;
	object = &task->objects[id];
	return object->kind && !object->retired ? object : NULL;
}

struct pvg_task *pvg_file_task_if_any(struct drm_file *file)
{
	struct pvg_file *priv = file->driver_priv;
	struct pvg_task *task;

	mutex_lock(&priv->lock);
	task = priv->task;
	mutex_unlock(&priv->lock);
	return task;
}

/* Whether a command's resource list may name an object of this kind. */
bool pvg_kind_is_resource(u8 kind)
{
	return kind == PVG_OBJECT_BUFFER || kind == PVG_OBJECT_TEXTURE ||
	       kind == PVG_OBJECT_SURFACE_TEXTURE;
}

/*
 * Takes an object out of the task. The host keeps what it made for a number
 * and does not look at the list again, so the entry is cleared and the host
 * is told: a buffer or a texture by the command that deletes a resource, a
 * function or a state by the command that carries one of the serializer's
 * delete operations. Only then is the memory or the surface the object named
 * let go, and the number free. With delete_nowait see pvg_delete.c.
 */
int pvg_object_destroy_ioctl(struct drm_device *drm, void *data,
			     struct drm_file *file)
{
	struct drm_pvg_object_destroy *args = data;
	struct pvg_task *task = pvg_file_task_if_any(file);
	struct pvg_object *object;
	unsigned int words;
	u32 payload[4];
	bool nowait;
	int idx, ret;

	if (args->pad)
		return -EINVAL;
	if (!task)
		return -ENOENT;

	mutex_lock(&task->lock);
	pvg_task_reap_deletes(task);
	object = pvg_task_object(task, args->id);
	if (!object) {
		ret = -ENOENT;
		goto out;
	}
	/* The host's view needs its texture, until the view's DELETE has gone in. */
	if (object->views > object->views_going) {
		ret = -EBUSY;
		goto out;
	}
	/*
	 * Queued submits may use it, held-back ones too. Without a wait for
	 * the DELETE only those not yet in the ring matter: see pvg_delete.c.
	 */
	nowait = READ_ONCE(pvg_delete_nowait) && task->child;
	if (nowait)
		ret = pvg_task_flush_held(task, PVG_TASK_TIMEOUT, true);
	else
		ret = pvg_task_drain(task, PVG_TASK_TIMEOUT, true);
	if (ret)
		goto out;
	/* The lock may have been let go while held-back ones were waited for. */
	object = pvg_task_object(task, args->id);
	if (!object) {
		ret = -ENOENT;
		goto out;
	}
	if (object->views > object->views_going) {
		ret = -EBUSY;
		goto out;
	}

	payload[0] = task->id;
	/*
	 * A view is deleted as a texture is. 40 with 1001, the serializer's
	 * delete for a texture, was seen to do it too.
	 */
	if (pvg_kind_is_resource(object->kind) || object->kind == PVG_OBJECT_TEXTURE_VIEW) {
		payload[1] = args->id;
		words = 2;
	} else {
		payload[1] = object->delete_op;
		payload[2] = RUXNPVG_OP_DELETE_BYTES;
		payload[3] = args->id;
		words = 4;
	}
	if (!task->defined || !drm_dev_enter(drm, &idx)) {
		ret = -ENODEV;
		goto not_deleted;
	}
	if (nowait) {
		/* The entry stays until the DELETE's stamp. */
		ret = pvg_object_delete_queue(task, object, args->id, payload, words);
		/* No memory for the job: it is sent and waited for, as before. */
		nowait = ret != -ENOMEM;
	}
	if (!nowait) {
		pvg_object_clear_entry(task, args->id);
		ret = pvg_task_send(task, words == 2 ? RUXNPVG_CMD_DELETE_RESOURCE :
				    RUXNPVG_CMD_DELETE_OBJECT, payload, words);
	}
	drm_dev_exit(idx);
	if (nowait)
		goto not_deleted;
	/* DELETEs not waited for, of its views too, were stamped before this one. */
	pvg_task_reap_deletes(task);
	if (!ret && object->views)
		/* A view the device did not delete holds it, as the host may. */
		object->retired = true;
	else if (!ret)
		pvg_object_release(task, object);
not_deleted:
	if (ret) {
		/* The host may still have it: what it names stays until the task ends. */
		pvg_object_clear_entry(task, args->id);
		pvg_task_report(task, PVG_OBJECT_NOT_DELETED, args->id, ret, 0,
				"object %u not deleted: %d\n", args->id, ret);
		object->retired = true;
	}
out:
	mutex_unlock(&task->lock);
	return ret;
}

int pvg_object_placement_ioctl(struct drm_device *drm, void *data,
			       struct drm_file *file)
{
	struct drm_pvg_object_placement *args = data;
	struct pvg_task *task = pvg_file_task_if_any(file);
	const __le64 *words;
	int ret = -ENOENT;

	if (args->pad)
		return -EINVAL;
	if (!task)
		return -ENOENT;

	mutex_lock(&task->lock);
	if (pvg_task_object(task, args->id)) {
		words = (const __le64 *)page_address(task->placements_pages) +
			args->id * PVG_PLACEMENT_WORDS;
		args->words[0] = le64_to_cpu(READ_ONCE(words[0]));
		args->words[1] = le64_to_cpu(READ_ONCE(words[1]));
		ret = 0;
	}
	mutex_unlock(&task->lock);
	return ret;
}
