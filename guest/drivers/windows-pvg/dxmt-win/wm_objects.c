// SPDX-License-Identifier: MIT
//
// winemetal's handle table and Foundation's part (retain, release,
// autorelease pools, arrays, strings).

#include "wm_kosm_enc_priv.h"

struct object objects[MOST_OBJECTS];
unsigned object_count = 1;   // handle 0 is no object

// Leaf lock (Level 3) protecting objects[], object_count, and free_handles[].
// Strict lock hierarchy: cb->cb_lock (1) -> rt_encoding (wm_kosm_rt_encode.c)
// -> global lock (2) -> obj_lock (3). The global lock alone is let go while its
// holder waits for the Mac (wm_kosm_let_go), or for a thread that makes what it
// needs (wm_kosm_make_begin). Nobody waits for such a thread holding the lock.
SRWLOCK obj_lock = SRWLOCK_INIT;

void wm_obj_read_lock(void)
{
	AcquireSRWLockShared(&obj_lock);
}

void wm_obj_read_unlock(void)
{
	ReleaseSRWLockShared(&obj_lock);
}

struct object *wm_obj_pin(obj_handle_t handle, enum kind kind)
{
	struct object *o = NULL;

	AcquireSRWLockShared(&obj_lock);
	if (handle && handle < __atomic_load_n(&object_count, __ATOMIC_ACQUIRE) &&
	    objects[handle].kind == kind) {
		LONG r = __atomic_load_n(&objects[handle].references, __ATOMIC_RELAXED);

		while (r > 0) {
			if (__atomic_compare_exchange_n(&objects[handle].references, &r, r + 1,
							false, __ATOMIC_ACQ_REL, __ATOMIC_RELAXED)) {
				o = &objects[handle];
				break;
			}
		}
	}
	ReleaseSRWLockShared(&obj_lock);
	return o;
}

// Handles given back by objects whose last reference went (release_object),
// used again before new ones.
static obj_handle_t free_handles[MOST_OBJECTS];
static unsigned free_handle_count;
// The innermost autorelease pool of this thread, as Foundation keeps them.
static _Thread_local obj_handle_t current_pool;

// What a program keeps: made by a create it can be told has failed.
static bool kept_kind(enum kind kind)
{
	switch (kind) {
	case K_BUFFER: case K_TEXTURE: case K_LIBRARY: case K_FUNCTION:
	case K_RENDER_PIPELINE: case K_COMPUTE_PIPELINE: case K_DEPTH_STENCIL:
	case K_SAMPLER: case K_HEAP: case K_RESIDENCY_SET:
	case K_COUNTER_HEAP: case K_ACCEL_STRUCT:
		return true;
	default:
		return false;
	}
}

obj_handle_t new_object(enum kind kind)
{
	obj_handle_t h = 0;

	AcquireSRWLockExclusive(&obj_lock);
	if (kept_kind(kind) && object_count - free_handle_count >= MOST_OBJECTS - HANDLES_KEPT_FOR_WORK) {
		unsigned in_use = object_count - free_handle_count;
		ReleaseSRWLockExclusive(&obj_lock);
		pvg_log("FAILED: out of object handles for kept objects (%u in use)", in_use);
		return 0;
	}
	if (free_handle_count) {
		h = free_handles[--free_handle_count];
	} else if (object_count == MOST_OBJECTS) {
		ReleaseSRWLockExclusive(&obj_lock);
		pvg_log("FAILED: out of object handles");
		return 0;
	} else {
		h = object_count;
		__atomic_store_n(&object_count, object_count + 1, __ATOMIC_RELEASE);
	}
	memset(&objects[h], 0, sizeof(objects[h]));
	objects[h].kind = kind;
	objects[h].references = 1;
	ReleaseSRWLockExclusive(&obj_lock);
	return h;
}

obj_handle_t new_data_object(void *copy, uint64_t length)
{
	obj_handle_t h = 0;

	AcquireSRWLockExclusive(&obj_lock);
	if (free_handle_count) {
		h = free_handles[--free_handle_count];
	} else if (object_count == MOST_OBJECTS) {
		ReleaseSRWLockExclusive(&obj_lock);
		pvg_log("FAILED: out of object handles");
		return 0;
	} else {
		h = object_count;
		__atomic_store_n(&object_count, object_count + 1, __ATOMIC_RELEASE);
	}
	memset(&objects[h], 0, sizeof(objects[h]));
	objects[h].kind = K_DATA;
	objects[h].references = 1;
	objects[h].u.data.data = copy;
	objects[h].u.data.length = length;
	ReleaseSRWLockExclusive(&obj_lock);
	return h;
}

struct object *get(obj_handle_t handle, enum kind kind)
{
	if (!handle || handle >= __atomic_load_n(&object_count, __ATOMIC_ACQUIRE) ||
	    objects[handle].kind != kind)
		return NULL;
	return &objects[handle];
}


obj_handle_t new_string(const char *text)
{
	obj_handle_t h = new_object(K_STRING);
	size_t n = strlen(text);

	if (!h)
		return 0;
	autorelease(h);
	objects[h].u.string.text = malloc(n + 1);
	if (objects[h].u.string.text)
		memcpy(objects[h].u.string.text, text, n + 1);
	return h;
}

void set_error(obj_handle_t *out, const char *text)
{
	obj_handle_t h = new_string(text);

	if (h)
		objects[h].kind = K_ERROR;
	pvg_log_at(__builtin_return_address(0), "FAILED: %s", text);
	if (out)
		*out = h;
}

// ---------------------------------------------------------------------
// Foundation's part.

void NSObject_retain(obj_handle_t obj)
{
	CALLED();
	AcquireSRWLockShared(&obj_lock);
	if (obj && obj < __atomic_load_n(&object_count, __ATOMIC_ACQUIRE) &&
	    objects[obj].kind != K_FREE) {
		LONG r = __atomic_load_n(&objects[obj].references, __ATOMIC_RELAXED);

		while (r > 0) {
			if (__atomic_compare_exchange_n(&objects[obj].references, &r, r + 1,
							false, __ATOMIC_ACQ_REL, __ATOMIC_RELAXED))
				break;
		}
	}
	ReleaseSRWLockShared(&obj_lock);
}

static void release_locked(obj_handle_t h);

static void free_handle_slot(obj_handle_t h)
{
	AcquireSRWLockExclusive(&obj_lock);
	objects[h].kind = K_FREE;
	free_handles[free_handle_count++] = h;
	ReleaseSRWLockExclusive(&obj_lock);
}

// An object's last reference has gone: what it holds goes, and its handle
// is used again. What Kosmodrom made leaves the device (wm_kosm_state.c).
static void destroy_object(obj_handle_t h)
{
	struct object *o = &objects[h];
	unsigned i;

	if (o->kind == K_COMMAND_BUFFER || o->kind == K_ENCODER ||
	    ((o->kind == K_BUFFER || o->kind == K_TEXTURE || o->kind == K_HEAP ||
	      o->kind == K_SAMPLER || o->kind == K_DEPTH_STENCIL ||
	      o->kind == K_LIBRARY || o->kind == K_FUNCTION ||
	      o->kind == K_COMPUTE_PIPELINE || o->kind == K_RENDER_PIPELINE ||
	      o->kind == K_EVENT || o->kind == K_FENCE ||
	      o->kind == K_COUNTER_HEAP || o->kind == K_ACCEL_STRUCT) &&
	     o->u.kosm.subkind != WK_NONE)) {
		obj_handle_t over = wm_kosm_destroy_object(h);

		if (over)
			release_locked(over);
		free_handle_slot(h);
		return;
	}

	switch (o->kind) {
	case K_DATA:
		// DispatchData_alloc_init owns a copy. Library creation has
		// already staged the bytes by the time its caller releases it.
		free(o->u.data.data);
		break;
	case K_STRING:
	case K_ERROR:
		free(o->u.string.text);
		break;
	case K_POOL:
		if (current_pool == h)
			current_pool = o->u.pool.outer;
		for (i = 0; i < o->u.pool.count; i++)
			release_locked(o->u.pool.held[i]);
		free(o->u.pool.held);
		break;
	case K_DEVICE:
	case K_ARRAY:
	case K_QUEUE:
		return;		// the one device, its array and its queues stay
	default:
		break;
	}
	free_handle_slot(h);
}

static void release_locked(obj_handle_t h)
{
	if (!h || h >= __atomic_load_n(&object_count, __ATOMIC_ACQUIRE) || objects[h].kind == K_FREE)
		return;
	if (InterlockedDecrement(&objects[h].references) == 0)
		destroy_object(h);
}

void NSObject_release(obj_handle_t obj)
{
	CALLED();
	if (!obj || obj >= __atomic_load_n(&object_count, __ATOMIC_ACQUIRE))
		return;
	for (;;) {
		LONG ref = __atomic_load_n(&objects[obj].references, __ATOMIC_ACQUIRE);

		if (ref <= 1)
			break;
		if (InterlockedCompareExchange(&objects[obj].references, ref - 1, ref) == ref)
			return;
	}
	// The thread that held the lock may be gone. Windows ends a process that
	// waits for it at once, before other DLLs have put their things in order.
	if (wm_process_ending())
		return;
	// Not wm_kosm_lock: with little room in the ring what goes is told later.
	EnterCriticalSection(&lock);
	release_locked(obj);
	LeaveCriticalSection(&lock);
}

// What Metal hands back autoreleased (command buffers, encoders, strings)
// belongs to the thread's innermost pool, and goes when the pool does.
// With no pool it is kept for good, as Foundation would leak it.
void autorelease(obj_handle_t h)
{
	struct object *p;
	obj_handle_t *held;

	if (!h || !current_pool)
		return;
	p = &objects[current_pool];
	if (p->kind != K_POOL)
		return;
	if (p->u.pool.count == p->u.pool.room) {
		unsigned room = p->u.pool.room ? 2 * p->u.pool.room : 64;

		held = realloc(p->u.pool.held, room * sizeof(*held));
		if (!held)
			return;
		p->u.pool.held = held;
		p->u.pool.room = room;
	}
	p->u.pool.held[p->u.pool.count++] = h;
}

obj_handle_t NSArray_object(obj_handle_t array, uint64_t index)
{
	struct object *a;

	CALLED();
	a = get(array, K_ARRAY);
	return a && index < a->u.array.count ? a->u.array.first + index : 0;
}

uint64_t NSArray_count(obj_handle_t array)
{
	struct object *a;

	CALLED();
	a = get(array, K_ARRAY);
	return a ? a->u.array.count : 0;
}

obj_handle_t NSAutoreleasePool_alloc_init(void)
{
	obj_handle_t h;

	CALLED();
	EnterCriticalSection(&lock);
	h = new_object(K_POOL);
	if (h) {
		objects[h].u.pool.outer = current_pool;
		current_pool = h;
	}
	LeaveCriticalSection(&lock);
	return h;
}

static const char *text_of(obj_handle_t str)
{
	if (!str || str >= object_count)
		return NULL;
	if (objects[str].kind != K_STRING && objects[str].kind != K_ERROR)
		return NULL;
	return objects[str].u.string.text;
}

uint32_t NSString_getCString(obj_handle_t str, char *buffer, uint64_t maxLength, enum WMTStringEncoding encoding)
{
	const char *text = text_of(str);
	size_t n;

	CALLED();
	(void)encoding;
	if (!text || !maxLength)
		return 0;
	n = strlen(text);
	if (n + 1 > maxLength)
		return 0;
	memcpy(buffer, text, n + 1);
	return 1;
}

uint64_t NSString_lengthOfBytesUsingEncoding(obj_handle_t str, enum WMTStringEncoding encoding)
{
	const char *text = text_of(str);

	CALLED();
	(void)encoding;
	return text ? strlen(text) : 0;
}

obj_handle_t NSString_string(const char *data, enum WMTStringEncoding encoding)
{
	obj_handle_t h;

	CALLED();
	(void)encoding;
	EnterCriticalSection(&lock);
	h = new_string(data ? data : "");
	LeaveCriticalSection(&lock);
	return h;
}

obj_handle_t NSString_alloc_init(const char *data, enum WMTStringEncoding encoding)
{
	CALLED();
	return NSString_string(data, encoding);
}

obj_handle_t NSObject_description(obj_handle_t obj)
{
	obj_handle_t h;
	const char *text = text_of(obj);

	CALLED();
	EnterCriticalSection(&lock);
	h = new_string(text ? text : "(an object of winemetal)");
	LeaveCriticalSection(&lock);
	return h;
}

// ---------------------------------------------------------------------
// Concurrent Kosm handle pinning and read-locked metadata snapshots.

bool wm_kosm_pin_cb(obj_handle_t cb_h, struct wm_kosm_cb **cb_out)
{
	struct object *c = wm_obj_pin(cb_h, K_COMMAND_BUFFER);

	if (!c)
		return false;
	if (!c->u.kosm_cb) {
		NSObject_release(cb_h);
		return false;
	}
	*cb_out = c->u.kosm_cb;
	return true;
}

bool wm_kosm_pin_enc(obj_handle_t enc_h, obj_handle_t *cb_h_out, struct wm_kosm_enc **enc_out)
{
	struct object *eo = wm_obj_pin(enc_h, K_ENCODER);
	struct wm_kosm_enc *e;
	struct wm_kosm_cb *cb = NULL;

	if (!eo)
		return false;
	e = eo->u.kosm_enc;
	if (!e || !e->cmdbuf_h || !wm_kosm_pin_cb(e->cmdbuf_h, &cb) || cb != e->cb) {
		if (cb)
			NSObject_release(e->cmdbuf_h);
		NSObject_release(enc_h);
		return false;
	}
	*cb_h_out = e->cmdbuf_h;
	*enc_out = e;
	return true;
}

uint64_t wm_kosm_tex_surface_token(obj_handle_t tex_h)
{
	uint64_t token = 0;

	if (!tex_h)
		return 0;
	wm_obj_read_lock();
	{
		struct object *t = get(tex_h, K_TEXTURE);

		if (t && t->u.kosm.subkind == WK_TEXTURE)
			token = t->u.kosm.surface_token;
	}
	wm_obj_read_unlock();
	return token;
}

bool wm_kosm_lookup_tex_meta(obj_handle_t tex_h, uint32_t *id_out, uint32_t *levels_out,
			     struct WMTTextureInfo *info_out)
{
	bool ok = false;

	wm_obj_read_lock();
	{
		struct object *t = get(tex_h, K_TEXTURE);

		if (t && t->u.kosm.subkind == WK_TEXTURE) {
			if (id_out)
				*id_out = t->u.kosm.id;
			if (levels_out)
				*levels_out = t->u.kosm.tex_levels;
			if (info_out)
				*info_out = t->u.kosm.tex_info;
			ok = true;
		}
	}
	wm_obj_read_unlock();
	return ok;
}

bool wm_kosm_lookup_id_size(obj_handle_t h, enum kind kind, enum wm_kosm_subkind subkind,
			    uint32_t *id_out, uint64_t *size_out)
{
	bool ok = false;

	wm_obj_read_lock();
	{
		struct object *o = get(h, kind);

		if (o && o->u.kosm.subkind == subkind) {
			if (id_out)
				*id_out = o->u.kosm.id;
			if (size_out)
				*size_out = o->u.kosm.size;
			ok = true;
		}
	}
	wm_obj_read_unlock();
	return ok;
}

// The device creates helper pipelines at startup. Say which placeholder
// was actually bound, never which ones happened to be built in.
// Copy under obj_lock. The slot's address is stable and only used as
// an opaque rate-limit key after unlocking.
static const void *bound_placeholder(obj_handle_t h, char *name)
{
	struct object *p = get(h, K_PLACEHOLDER);
	if (p) {
		memcpy(name, p->u.placeholder_name, sizeof(p->u.placeholder_name));
		name[sizeof(p->u.placeholder_name) - 1] = 0;
	}
	return p;
}

bool wm_kosm_lookup_render_pso(obj_handle_t pso_h, uint32_t *id_out, bool *blending_out,
			       bool *multi_draw_out)
{
	bool ok = false;
	char name[sizeof(objects[0].u.placeholder_name)];
	const void *site = NULL;

	wm_obj_read_lock();
	{
		struct object *p = get(pso_h, K_RENDER_PIPELINE);

		if (!p && lens_enabled(LENS_LIGHT))
			site = bound_placeholder(pso_h, name);

		if (p && p->u.kosm.subkind == WK_RENDER_PIPELINE) {
			if (id_out)
				*id_out = p->u.kosm.id;
			if (blending_out)
				*blending_out = p->u.kosm.blending;
			if (multi_draw_out)
				*multi_draw_out = p->u.kosm.multi_draw;
			ok = true;
		}
	}
	wm_obj_read_unlock();
	if (site)
		lens_fault(LENS_STAND_IN, site, name);
	return ok;
}

bool wm_kosm_lookup_compute_pso(obj_handle_t pso_h, uint32_t *id_out, bool *persistent_out)
{
	bool ok = false;
	char name[sizeof(objects[0].u.placeholder_name)];
	const void *site = NULL;

	wm_obj_read_lock();
	{
		struct object *p = get(pso_h, K_COMPUTE_PIPELINE);

		if (!p && lens_enabled(LENS_LIGHT))
			site = bound_placeholder(pso_h, name);

		if (p && p->u.kosm.subkind == WK_COMPUTE_PIPELINE) {
			if (id_out)
				*id_out = p->u.kosm.id;
			if (persistent_out)
				*persistent_out = p->u.kosm.persistent_compute;
			ok = true;
		}
	}
	wm_obj_read_unlock();
	if (site)
		lens_fault(LENS_STAND_IN, site, name);
	return ok;
}

bool wm_kosm_buf_info(obj_handle_t buf_h, uint64_t offset, struct kosm_ref *ref_out,
		     uint64_t *gpu_out, uint64_t *avail_out, bool *was_fresh_out)
{
	bool ok = false;

	wm_obj_read_lock();
	{
		struct object *b = get(buf_h, K_BUFFER);

		if (b && b->u.kosm.subkind == WK_BUFFER) {
			struct wm_kosm_obj *k = &b->u.kosm;
			bool was_fresh = __atomic_exchange_n(&k->fresh, false, __ATOMIC_ACQ_REL);

			if (offset > k->size)
				offset = k->size;
			if (ref_out) {
				if (k->is_private) {
					ref_out->region = k->id | KOSM_REF_BUFFER_BIT;
					ref_out->offset = (uint32_t)offset;
				} else {
					ref_out->region = k->region_id;
					ref_out->offset = k->slab_offset + (uint32_t)offset;
				}
			}
			if (gpu_out)
				*gpu_out = k->gpu_address + offset;
			if (avail_out)
				*avail_out = k->size > offset ? k->size - offset : 0;
			if (was_fresh_out)
				*was_fresh_out = was_fresh;
			ok = true;
		}
	}
	wm_obj_read_unlock();
	return ok;
}
