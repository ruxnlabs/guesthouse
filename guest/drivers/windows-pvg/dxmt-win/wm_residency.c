// SPDX-License-Identifier: MIT
//
// winemetal over ruxnpvg: residency sets (MTLResidencySet) and attaching them
// to command queues for D3D12 bindless descriptor heaps.

#include "wm_internal.h"

static void add_one(struct object *rset, obj_handle_t alloc)
{
	unsigned i;
	obj_handle_t *more;

	if (!alloc || alloc >= object_count || objects[alloc].kind == K_FREE)
		return;
	for (i = 0; i < rset->u.residency.count; i++)
		if (rset->u.residency.items[i] == alloc)
			return;
	if (rset->u.residency.count == rset->u.residency.room) {
		unsigned room = rset->u.residency.room ? rset->u.residency.room * 2 : 64;

		more = realloc(rset->u.residency.items, room * sizeof(*more));
		if (!more)
			return;
		rset->u.residency.items = more;
		rset->u.residency.room = room;
	}
	rset->u.residency.items[rset->u.residency.count++] = alloc;
}

static void remove_one(struct object *rset, obj_handle_t alloc)
{
	unsigned i;

	for (i = 0; i < rset->u.residency.count; i++) {
		if (rset->u.residency.items[i] == alloc) {
			rset->u.residency.items[i] = rset->u.residency.items[--rset->u.residency.count];
			return;
		}
	}
}

void wm_residency_destroy(struct object *o)
{
	free(o->u.residency.items);
	o->u.residency.items = NULL;
	o->u.residency.count = o->u.residency.room = 0;
}

void wm_queue_destroy(struct object *o)
{
	free(o->u.queue.sets);
	o->u.queue.sets = NULL;
	o->u.queue.set_count = o->u.queue.set_room = 0;
}

obj_handle_t MTLDevice_newResidencySet(obj_handle_t dev, uint64_t init_capacity, obj_handle_t *err_out)
{
	obj_handle_t h = 0;

	CALLED();
	(void)dev;
	if (err_out)
		*err_out = 0;
	if (wm_kosm_on) {
		EnterCriticalSection(&lock);
		h = new_object(K_RESIDENCY_SET);
		LeaveCriticalSection(&lock);
		return h;
	}
	EnterCriticalSection(&lock);
	h = new_object(K_RESIDENCY_SET);
	if (h && init_capacity) {
		unsigned cap = init_capacity > 4096 ? 4096 : (unsigned)init_capacity;
		obj_handle_t *items = malloc(cap * sizeof(*items));

		if (items) {
			objects[h].u.residency.items = items;
			objects[h].u.residency.room = cap;
		}
	}
	LeaveCriticalSection(&lock);
	if (!h) {
		pvg_log("FAILED: newResidencySet");
		if (err_out) {
			EnterCriticalSection(&lock);
			set_error(err_out, "out of handles for residency set");
			LeaveCriticalSection(&lock);
		}
	}
	return h;
}

void MTLResidencySet_addAllocations(obj_handle_t residency_set, const obj_handle_t *allocations, uint64_t count)
{
	struct object *r;
	uint64_t i;

	CALLED();
	if (wm_kosm_on || !allocations || !count)
		return;
	EnterCriticalSection(&lock);
	r = get(residency_set, K_RESIDENCY_SET);
	if (r) {
		for (i = 0; i < count; i++)
			add_one(r, allocations[i]);
		r->u.residency.dirty = true;
	}
	LeaveCriticalSection(&lock);
}

void MTLResidencySet_removeAllocations(obj_handle_t residency_set, const obj_handle_t *allocations, uint64_t count)
{
	struct object *r;
	uint64_t i;

	CALLED();
	if (wm_kosm_on || !allocations || !count)
		return;
	EnterCriticalSection(&lock);
	r = get(residency_set, K_RESIDENCY_SET);
	if (r) {
		for (i = 0; i < count; i++)
			remove_one(r, allocations[i]);
		r->u.residency.dirty = true;
	}
	LeaveCriticalSection(&lock);
}

void MTLResidencySet_removeAllAllocations(obj_handle_t residency_set)
{
	struct object *r;

	CALLED();
	if (wm_kosm_on)
		return;
	EnterCriticalSection(&lock);
	r = get(residency_set, K_RESIDENCY_SET);
	if (r) {
		r->u.residency.count = 0;
		r->u.residency.dirty = true;
	}
	LeaveCriticalSection(&lock);
}

void MTLResidencySet_commit(obj_handle_t residency_set)
{
	struct object *r;

	CALLED();
	if (wm_kosm_on)
		return;
	EnterCriticalSection(&lock);
	r = get(residency_set, K_RESIDENCY_SET);
	if (r)
		r->u.residency.dirty = false;
	LeaveCriticalSection(&lock);
}

void MTLCommandQueue_addResidencySet(obj_handle_t queue, obj_handle_t residency_set)
{
	struct object *q, *r;
	unsigned i;
	obj_handle_t *more;

	CALLED();
	if (wm_kosm_on)
		return;
	EnterCriticalSection(&lock);
	q = get(queue, K_QUEUE);
	r = get(residency_set, K_RESIDENCY_SET);
	if (q && r) {
		for (i = 0; i < q->u.queue.set_count; i++) {
			if (q->u.queue.sets[i] == residency_set) {
				LeaveCriticalSection(&lock);
				return;
			}
		}
		if (q->u.queue.set_count == q->u.queue.set_room) {
			unsigned room = q->u.queue.set_room ? q->u.queue.set_room * 2 : 8;

			more = realloc(q->u.queue.sets, room * sizeof(*more));
			if (more) {
				q->u.queue.sets = more;
				q->u.queue.set_room = room;
			}
		}
		if (q->u.queue.set_count < q->u.queue.set_room)
			q->u.queue.sets[q->u.queue.set_count++] = residency_set;
	}
	LeaveCriticalSection(&lock);
}

static void add_res_id(struct pvgx_resources *res, uint32_t id)
{
	unsigned i;

	if (!id || res->overflow)
		return;
	for (i = 0; i < res->count; i++) {
		if (res->ids[i] == id)
			return;
	}
	if (res->count < PVGX_MOST_RESOURCES)
		pvgx_use(res, id, PVGX_RESOURCE_WRITTEN);
}

static void add_allocation(struct pvgx_resources *res, obj_handle_t h)
{
	struct object *o;
	unsigned i;

	if (!h || h >= object_count || objects[h].kind == K_FREE)
		return;
	o = &objects[h];
	switch (o->kind) {
	case K_BUFFER:
		add_res_id(res, o->u.buffer.number);
		break;
	case K_TEXTURE:
		add_res_id(res, o->u.texture.listed ? o->u.texture.listed : o->u.texture.number);
		if (o->u.texture.stencil_number)
			add_res_id(res, o->u.texture.stencil_number);
		break;
	case K_HEAP:
		add_res_id(res, o->u.heap.number);
		for (i = 0; i < o->u.heap.child_count; i++)
			add_allocation(res, o->u.heap.children[i]);
		break;
	default:
		break;
	}
}

void wm_residency_apply(struct command_buffer *cb)
{
	struct object *q;
	unsigned i, j;

	if (!cb || !cb->queue)
		return;
	q = get(cb->queue, K_QUEUE);
	if (!q)
		return;
	for (i = 0; i < q->u.queue.set_count; i++) {
		struct object *r = get(q->u.queue.sets[i], K_RESIDENCY_SET);

		if (!r)
			continue;
		for (j = 0; j < r->u.residency.count; j++)
			add_allocation(&cb->resources, r->u.residency.items[j]);
	}
}

struct res_use {
	uint32_t id;
	uint32_t usage;
};

struct res_use_list {
	struct res_use entries[PVGX_MOST_RESOURCES];
	unsigned count;
};

static void push_res_use(struct res_use_list *list, uint32_t id, uint32_t usage)
{
	unsigned i;

	if (!id || !usage)
		return;
	for (i = 0; i < list->count; i++) {
		if (list->entries[i].id == id) {
			list->entries[i].usage |= usage;
			return;
		}
	}
	if (list->count < PVGX_MOST_RESOURCES) {
		list->entries[list->count].id = id;
		list->entries[list->count].usage = usage;
		list->count++;
	}
}

static void collect_allocation(struct res_use_list *list, obj_handle_t h)
{
	struct object *o;
	unsigned i;

	if (!h || h >= object_count || objects[h].kind == K_FREE)
		return;
	o = &objects[h];
	switch (o->kind) {
	case K_BUFFER:
		push_res_use(list, o->u.buffer.number, WMTResourceUsageRead | WMTResourceUsageWrite);
		break;
	case K_TEXTURE: {
		uint32_t tu = o->u.texture.info.usage;
		uint32_t usage = ((tu & WMTTextureUsageShaderRead) ? WMTResourceUsageRead : 0) |
				 ((tu & WMTTextureUsageShaderWrite) ? WMTResourceUsageWrite : 0);

		if (usage) {
			uint32_t base = o->u.texture.listed ? o->u.texture.listed : o->u.texture.number;

			push_res_use(list, base, usage);
			if (o->u.texture.view_number)
				push_res_use(list, o->u.texture.view_number, usage);
			if (o->u.texture.listed && o->u.texture.number && o->u.texture.number != o->u.texture.listed)
				push_res_use(list, o->u.texture.number, usage);
			if (o->u.texture.stencil_number)
				push_res_use(list, o->u.texture.stencil_number, usage);
		}
		break;
	}
	case K_HEAP:
		if (o->u.heap.number)
			push_res_use(list, o->u.heap.number, WMTResourceUsageRead | WMTResourceUsageWrite);
		for (i = 0; i < o->u.heap.child_count; i++)
			collect_allocation(list, o->u.heap.children[i]);
		break;
	default:
		break;
	}
}

static bool collect_residency_uses(struct command_buffer *cb, struct res_use_list *list)
{
	struct object *q;
	unsigned i, j;

	list->count = 0;
	if (!cb || !cb->queue)
		return false;
	q = get(cb->queue, K_QUEUE);
	if (!q || !q->u.queue.set_count)
		return false;
	for (i = 0; i < q->u.queue.set_count; i++) {
		struct object *r = get(q->u.queue.sets[i], K_RESIDENCY_SET);

		if (!r)
			continue;
		for (j = 0; j < r->u.residency.count; j++)
			collect_allocation(list, r->u.residency.items[j]);
	}
	wm_residency_apply(cb);
	return list->count != 0;
}

void wm_residency_encode_compute(struct command_buffer *cb, struct pvgx_encoder *enc)
{
	struct res_use_list *list = calloc(1, sizeof(*list));
	unsigned i;

	if (!list)
		return;
	if (!collect_residency_uses(cb, list)) {
		free(list);
		return;
	}
	for (i = 0; i < list->count; i++)
		pvg_wire_compute_use_resource(enc->wire, list->entries[i].id, list->entries[i].usage);
	free(list);
}

void wm_residency_encode_render(struct command_buffer *cb, struct pvgx_encoder *enc)
{
	static const uint32_t usage_groups[3] = {
		WMTResourceUsageRead,
		WMTResourceUsageWrite,
		WMTResourceUsageRead | WMTResourceUsageWrite,
	};
	struct res_use_list *list = calloc(1, sizeof(*list));
	unsigned g, i;

	if (!list)
		return;
	if (!collect_residency_uses(cb, list)) {
		free(list);
		return;
	}
	for (g = 0; g < ARRAYSIZE(usage_groups); g++) {
		uint32_t batch[32];
		uint32_t n = 0;

		for (i = 0; i < list->count; i++) {
			if (list->entries[i].usage != usage_groups[g])
				continue;
			batch[n++] = list->entries[i].id;
			if (n == ARRAYSIZE(batch)) {
				pvg_wire_use_resources(enc->wire, batch, n, usage_groups[g],
						       WMTRenderStageVertex | WMTRenderStageFragment);
				n = 0;
			}
		}
		if (n)
			pvg_wire_use_resources(enc->wire, batch, n, usage_groups[g],
					       WMTRenderStageVertex | WMTRenderStageFragment);
	}
	free(list);
}
