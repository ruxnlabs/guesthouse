// SPDX-License-Identifier: MIT
// RT v2 storage and size queries. No access to application buffer contents.
// The context lock serializes ring writes, cache changes and buffer teardown.
#include "wm_kosm_enc_priv.h"
#include "wm_kosm_rt.h"

static bool track_blobs;

void wm_rt_enable_tracking(void)
{
	__atomic_store_n(&track_blobs, true, __ATOMIC_RELEASE);
}

const struct kosm_rt_caps *wm_rt_caps(void)
{
	const struct kosm_device_page *page = wm_kosm_device_page();
	if (!page || !(page->caps.features2 & KOSM_FEATURE2_RT_V2))
		return NULL;
	const struct kosm_rt_caps *rt = (const void *)((const uint8_t *)page + KOSM_RT_CAPS_OFFSET);
	return rt->bytes >= sizeof(*rt) && !rt->flags ? rt : NULL;
}

// Both the inner device and the DDI can ask. Require the negotiated
// query protocol as well as storage and fragment support in features2.
WINEMETAL_API bool RuxnKosmHasRaytracing(void)
{
	EnterCriticalSection(&lock);
	const struct kosm_device_page *page = wm_open_device() ? wm_kosm_device_page() : NULL;
	bool ok = page && wm_kosm_has_ray_query() && (page->caps.features2 & KOSM_FEATURE2_RT_RENDER) && wm_rt_caps();
	if (ok)
		wm_rt_enable_tracking();
	LeaveCriticalSection(&lock);
	return ok;
}

// The compacted-size command writes one private, host-visible word.
// The same dispatch which clamps it to the retained header writes the
// application result. A subsequent COMPACT can shrink the Metal storage
// if this query has already completed. Never wait or map the user's UAV.
struct wm_rt_compaction {
	struct wm_rt_compaction *next;
	struct wm_kosm_slab *slab;
	uint64_t *word, after;
	uint32_t offset, length, refs;
};

static void release_size(struct wm_rt_compaction *q)
{
	if (q && !--q->refs) {
		wm_kosm_shared_free_deferred(q->slab, q->offset, q->length, q->after);
		free(q);
	}
}

void wm_rt_forget_size(struct wm_rt_storage *s)
{
	release_size(s->compaction);
	s->compaction = NULL;
}

uint64_t wm_rt_record_size(struct wm_kosm_cb *cb, struct wm_rt_storage *s)
{
	wm_rt_forget_size(s);
	struct wm_rt_compaction *q = calloc(1, sizeof(*q));
	uint32_t region;
	uint64_t gpu;
	void *mapped;
	if (!q || !wm_kosm_shared_alloc(8, 8, false, &q->slab, &region, &q->offset, &q->length, &gpu, &mapped)) {
		free(q);
		return 0;
	}
	q->word = mapped;
	*q->word = 0;
	q->refs = 2;
	q->next = cb->rt_sizes;
	cb->rt_sizes = s->compaction = q;
	return gpu;
}

uint64_t wm_rt_completed_size(const struct wm_rt_storage *s)
{
	const struct wm_rt_compaction *q = s->compaction;
	if (!q || !q->after || wm_kosm_completed() < q->after)
		return 0;
	uint64_t size = *q->word;
	if (!size || size > s->size)
		return 0;
	return size < s->retained ? s->retained : size;
}

// A deserialization has no application-provided scratch buffer. Small
// requests fit in the command buffer slab. The largest structures need
// a dedicated private allocation, retired with the owning submission.
struct wm_rt_scratch {
	struct wm_rt_scratch *next;
	uint32_t id;
};

bool wm_rt_alloc_scratch(struct wm_kosm_cb *cb, uint64_t length, uint64_t *gpu)
{
	if (!length)
		return false;
	// The slab allocator marks the command buffer failed on refusal.
	// Skip it altogether for requests beyond a slab on this architecture.
	if (length <= wm_kosm_slab_bytes())
		return wm_rt_alloc_slab(cb, length, gpu);
	struct wm_rt_scratch *s = malloc(sizeof(*s));
	if (!s || !wm_kosm_temp_buffer(length, &s->id, gpu)) {
		free(s);
		return false;
	}
	s->next = cb->rt_scratch;
	cb->rt_scratch = s;
	return true;
}

void wm_rt_retire(struct wm_kosm_cb *cb, uint64_t after)
{
	while (cb->rt_sizes) {
		struct wm_rt_compaction *q = cb->rt_sizes;
		cb->rt_sizes = q->next;
		q->after = after;
		release_size(q);
	}
	// A commit on another queue can take last_commit + 1 while this
	// buffer is still being encoded. Retire only on our own submission.
	while (cb->rt_replaced) {
		struct wm_rt_storage *s = cb->rt_replaced;
		cb->rt_replaced = s->next;
		wm_kosm_defer_id_destroy(s->id, after);
		free(s);
	}
	while (cb->rt_scratch) {
		struct wm_rt_scratch *s = cb->rt_scratch;
		cb->rt_scratch = s->next;
		wm_kosm_defer_id_destroy(s->id, after);
		free(s);
	}
}

static bool value(uint32_t slot, uint32_t serial, uint64_t *result)
{
	uint32_t status;
	return wm_kosm_wait_value(slot, serial, result, &status) && !status;
}

// Cache exact shapes, including all flags and strides. Address changes never
// affect the key. Keep space bounded independently of an application's BLAS.
#define RT_CACHE_ENTRIES 256u
#define RT_CACHE_GEOMETRIES 8u
struct rt_cached_sizes {
	uint32_t type, flags, count;
	struct kosm_as_geometry g[RT_CACHE_GEOMETRIES];
	uint64_t sizes[3];
};

static struct rt_cached_sizes sizes_cache[RT_CACHE_ENTRIES];

static struct rt_cached_sizes *cache_slot(const struct wm_rt_plan *plan,
					  const struct kosm_as_geometry *g, uint32_t bytes)
{
	uint32_t h = (plan->type * 31 + plan->flags) * 31 + plan->count;
	// Hash only the shape fields, compare everything on lookup.
	for (uint32_t i = 0; i < bytes / sizeof(*g); i++) {
		h = (h * 31 + g[i].primitives) * 31 + g[i].vertex_format;
		h = (h * 31 + g[i].stride) * 31 + g[i].flags;
	}
	return &sizes_cache[(h * 2654435761u) >> 24];
}

static bool query_sizes(const struct wm_rt_plan *p, const struct kosm_as_geometry *g,
			uint32_t bytes, uint64_t sizes[3])
{
	struct kosm_query_as_sizes2 r = {
		.hdr = KOSM_HDR(KOSM_OP_QUERY_AS_SIZES2, KOSM_WORDS(r), 0),
		.type = p->type, .flags = p->flags, .count = p->count,
	};
	struct wm_kosm_slab *slab = NULL;
	uint32_t len = 0;
	uint64_t gpu;
	void *mapped;
	bool ok = false;

	if (bytes) {
		if (!wm_kosm_shared_alloc(bytes, 4, false, &slab, &r.geometries.region,
					  &r.geometries.offset, &len, &gpu, &mapped))
			return false;
		memcpy(mapped, g, bytes);
	}
	for (unsigned i = 0; i < 3; i++)
		if (!(r.slot[i] = wm_kosm_alloc_id(true)))
			goto done;
	r.serial = wm_kosm_next_serial();
	if (!wm_kosm_ring_write(&r, sizeof(r)))
		goto done;
	ok = true;
	// A zero update scratch size is a valid result, including with ALLOW_UPDATE.
	for (unsigned i = 0; i < 3; i++)
		ok &= value(r.slot[i], r.serial, &sizes[i]);
done:
	for (unsigned i = 0; i < 3; i++)
		wm_kosm_free_id(r.slot[i]);
	if (slab)
		wm_kosm_shared_free_deferred(slab, r.geometries.offset, len, wm_kosm_last_commit());
	return ok;
}

bool wm_rt_query(const struct pvg_rt_inputs *in, struct wm_rt_plan *plan, uint64_t sizes[3])
{
	const struct kosm_rt_caps *caps = wm_rt_caps();
	struct kosm_as_geometry local[RT_CACHE_GEOMETRIES], *g = local;
	if (!caps || !in || (!in->top && in->count > PVG_RT_MAX_GEOMETRIES))
		return false;
	uint32_t bytes = in->top ? 0 : in->count * sizeof(*g);
	if (bytes > sizeof(local) && !(g = malloc(bytes)))
		return false;
	bool ok = wm_rt_plan(caps, in, g, true, 0, plan);
	if (ok) {
		struct rt_cached_sizes *entry = bytes <= sizeof(local) ? cache_slot(plan, g, bytes) : NULL;
		if (entry && entry->type == plan->type && entry->flags == plan->flags &&
		    entry->count == plan->count && !memcmp(entry->g, g, bytes)) {
			memcpy(sizes, entry->sizes, sizeof(entry->sizes));
		} else {
			ok = query_sizes(plan, g, bytes, sizes);
			if (ok && entry) {
				entry->type = plan->type;
				entry->flags = plan->flags;
				entry->count = plan->count;
				memcpy(entry->g, g, bytes);
				memcpy(entry->sizes, sizes, sizeof(entry->sizes));
			}
		}
	}
	if (g != local)
		free(g);
	return ok;
}

WINEMETAL_API bool RuxnKosmQueryAs2(const struct pvg_rt_inputs *in, struct pvg_rt_sizes *out)
{
	struct wm_rt_plan plan;
	uint64_t sizes[3];
	if (!out)
		return false;
	memset(out, 0, sizeof(*out));
	wm_kosm_lock();
	bool ok = wm_rt_query(in, &plan, sizes) && wm_rt_sizes(&plan, sizes, out);
	LeaveCriticalSection(&lock);
	return ok;
}


// Private buffers cannot be CPU-mapped. Keep only the geometry layout for
// serialized ranges in flight. Contents, including the BLAS VA table, are
// always taken from the serialized buffer at execution. Uploads can supply
// the same layout from their self-contained DXR header and descriptor list.
struct wm_rt_blob {
	struct wm_rt_blob *next;
	uint64_t offset, bytes;
	struct wm_rt_shape *shape;
};

static void release_shape(struct wm_rt_shape *shape)
{
	if (shape && !--shape->refs)
		free(shape);
}

void wm_rt_share_shape(struct wm_rt_storage *dst, const struct wm_rt_storage *src)
{
	src->shape->refs++;
	release_shape(dst->shape);
	dst->shape = src->shape;
}

static struct wm_rt_shape *make_shape(uint32_t type, uint32_t flags, uint32_t count)
{
	size_t n = type == KOSM_AS2_BOTTOM ? count : 0;
	struct wm_rt_shape *s = malloc(sizeof(*s) + n * sizeof(s->geometries[0]));
	if (s)
		*s = (struct wm_rt_shape){.refs = 1, .type = type, .flags = flags, .count = count};
	return s;
}

bool wm_rt_capture_shape(struct wm_rt_storage *s, const struct pvg_rt_inputs *in)
{
	struct wm_rt_shape *shape = s->shape;
	if (!shape || shape->refs != 1 || shape->type != s->type || shape->count != s->count) {
		shape = make_shape(s->type, s->flags, s->count);
		if (!shape)
			return false;
		release_shape(s->shape);
		s->shape = shape;
	}
	shape->flags = s->flags;
	if (in->top)
		return true;
	uint64_t off = (uint64_t)WM_RT_DESC_BYTES * s->count;
	for (uint32_t i = 0; i < s->count; ++i) {
		const struct pvg_rt_geometry *g = &in->geometries[i];
		uint32_t count = g->index_format ? g->index_count : g->vertices;
		bool transform = g->transform && count;
		shape->geometries[i] = (struct pvg_rt_geometry){
			.input = off + (transform ? 48 : 0), .transform = transform ? off : 0,
			.vertices = count, .stride = wm_rt_capture_stride(g), .format = g->format,
			.flags = g->flags, .boxes = g->boxes,
		};
		off += wm_rt_capture_bytes(g, g->boxes ? count : count / 3);
	}
	return true;
}

static void forget_blobs(struct wm_kosm_obj *k, uint64_t offset, uint64_t bytes)
{
	struct wm_rt_blob **link = &k->rt_blobs;
	while (*link) {
		struct wm_rt_blob *b = *link;
		if (b->offset < offset + bytes && offset < b->offset + b->bytes) {
			*link = b->next;
			release_shape(b->shape);
			free(b);
		} else {
			link = &b->next;
		}
	}
}

static bool remember_blob(struct wm_kosm_obj *k, uint64_t offset, uint64_t bytes, struct wm_rt_shape *shape)
{
	if (offset > k->size || bytes > k->size - offset)
		return false;
	struct wm_rt_blob *b = malloc(sizeof(*b));
	if (!b)
		return false;
	shape->refs++;
	forget_blobs(k, offset, bytes);
	*b = (struct wm_rt_blob){.next = k->rt_blobs, .offset = offset, .bytes = bytes, .shape = shape};
	k->rt_blobs = b;
	return true;
}

bool wm_rt_store_blob(obj_handle_t buffer, uint64_t va, const struct wm_rt_storage *s)
{
	struct object *o = get(buffer, K_BUFFER);
	return o && remember_blob(&o->u.kosm, va - o->u.kosm.gpu_address, wm_rt_export_bytes(s, true), s->shape);
}

static struct wm_rt_shape *mapped_shape(const struct wm_kosm_obj *k, uint64_t off, uint64_t available,
					uint64_t *length)
{
	static const uint64_t id[] = PVG_RT_SERIAL_ID;
	uint64_t h[7], meta[2];
	if (!k->cpu_va || available < 72 || off > k->size || available > k->size - off)
		return NULL;
	const unsigned char *src = (const unsigned char *)k->cpu_va + off;
	if (memcmp(src, id, sizeof(id)))
		return NULL;
	memcpy(h, src, sizeof(h));
	if (h[6] > PVG_RT_MAX_INSTANCES || h[4] > available || h[4] < 72 + h[6] * 8)
		return NULL;
	memcpy(meta, src + 56 + h[6] * 8, sizeof(meta));
	uint32_t type = (uint32_t)meta[0], flags = meta[0] >> 32;
	if (flags & ~31u)
		return NULL;
	*length = h[4];
	if (type == KOSM_AS2_TOP)
		return h[6] == meta[1] && h[4] == 72 + 72 * h[6] ? make_shape(type, flags, (uint32_t)h[6]) : NULL;
	uint64_t offset = meta[1] * WM_RT_DESC_BYTES;
	if (type != KOSM_AS2_BOTTOM || h[6] || meta[1] > PVG_RT_MAX_GEOMETRIES || h[4] < 72 + offset)
		return NULL;
	struct wm_rt_shape *s = make_shape(type, flags, (uint32_t)meta[1]);
	if (!s)
		return NULL;
	for (uint32_t i = 0; i < s->count; ++i) {
		uint64_t d[7];
		memcpy(d, src + 72 + WM_RT_DESC_BYTES * i, sizeof(d));
		bool boxes = (uint32_t)d[0] == 1;
		struct pvg_rt_geometry *g = &s->geometries[i];
		*g = (struct pvg_rt_geometry){
			.boxes = boxes, .flags = d[0] >> 32, .format = boxes ? 0 : d[2] >> 32,
			.vertices = boxes ? (uint32_t)d[1] : d[3] >> 32, .stride = boxes ? d[3] : d[6],
			.input = offset + (!boxes && d[1] ? 48 : 0), .transform = !boxes && d[1] ? offset : 0,
		};
		if ((uint32_t)d[0] > 1 || (boxes && d[1] > UINT32_MAX) || g->stride != wm_rt_capture_stride(g) ||
		    (!boxes && (!wm_rt_format(g->format).size || g->vertices % 3 || (g->transform && !g->vertices))))
			goto invalid;
		offset += wm_rt_capture_bytes(g, boxes ? g->vertices : g->vertices / 3);
	}
	if (h[4] == 72 + offset)
		return s;
invalid:
	release_shape(s);
	return NULL;
}

// Track full serialized copies at replay, including a mapped upload into a
// default heap. Patching the pointer array does not change the stored shape.
void wm_rt_track_copy(obj_handle_t src, uint64_t src_offset, obj_handle_t dst, uint64_t dst_offset, uint64_t bytes)
{
	if (bytes < 72 || !__atomic_load_n(&track_blobs, __ATOMIC_ACQUIRE))
		return;
	if (src == dst && (src_offset < dst_offset ? dst_offset - src_offset : src_offset - dst_offset) < bytes)
		return;
	EnterCriticalSection(&lock);
	struct object *a = get(src, K_BUFFER), *b = get(dst, K_BUFFER);
	if (a && b) {
		struct wm_kosm_obj *from = &a->u.kosm, *to = &b->u.kosm;
		uint64_t n;
		struct wm_rt_shape *upload = mapped_shape(from, src_offset, bytes, &n);
		if (upload) {
			remember_blob(to, dst_offset, n, upload);
			release_shape(upload);
		} else if (from->rt_blobs) {
			// A copy can cover a range containing multiple blobs. The
			// source and destination ranges must be disjoint.
			for (struct wm_rt_blob *p = from->rt_blobs; p; p = p->next) {
				uint64_t delta = p->offset - src_offset;
				if (delta <= bytes && p->bytes <= bytes - delta && dst_offset <= UINT64_MAX - delta)
					remember_blob(to, dst_offset + delta, p->bytes, p->shape);
			}
		}
	}
	LeaveCriticalSection(&lock);
}

bool wm_rt_decode_blob(obj_handle_t buffer, uint64_t va, struct pvg_rt_inputs *in)
{
	struct object *o = get(buffer, K_BUFFER);
	if (!o)
		return false;
	struct wm_kosm_obj *k = &o->u.kosm;
	uint64_t offset = va - k->gpu_address, size;
	if (offset >= k->size)
		return false;
	struct wm_rt_shape *s = mapped_shape(k, offset, k->size - offset, &size);
	if (!s) {
		for (struct wm_rt_blob *b = k->rt_blobs; b; b = b->next)
			if (b->offset == offset) {
				s = b->shape;
				s->refs++;
				break;
			}
	}
	if (!s)
		return false;
	bool top = s->type == KOSM_AS2_TOP;
	*in = (struct pvg_rt_inputs){.top = top, .count = s->count, .flags = s->flags};
	if (top) {
		in->instances = va + 72 + 8ull * s->count;
	} else if (s->count) {
		struct pvg_rt_geometry *g = malloc(s->count * sizeof(*g));
		if (!g) {
			release_shape(s);
			return false;
		}
		in->geometries = g;
		for (uint32_t i = 0; i < s->count; ++i) {
			g[i] = s->geometries[i];
			g[i].input += va + 72;
			if (g[i].transform)
				g[i].transform += va + 72;
		}
	}
	release_shape(s);
	return true;
}

#define RT_BUCKETS 4096u
static struct wm_rt_storage *buckets[RT_BUCKETS];

static struct wm_rt_storage **bucket(uint64_t va)
{
	return &buckets[((va >> 8) ^ (va >> 16) ^ (va >> 28)) & (RT_BUCKETS - 1)];
}

static void unlink_storage(struct wm_rt_storage *s)
{
	struct wm_rt_storage **link = bucket(s->va);
	while (*link && *link != s)
		link = &(*link)->bucket_next;
	if (*link)
		*link = s->bucket_next;
	wm_rt_forget_size(s);
	release_shape(s->shape);
}

void wm_rt_free_buffer(struct wm_kosm_obj *k, uint64_t after)
{
	forget_blobs(k, 0, k->size);
	while (k->structures) {
		struct wm_rt_storage *s = k->structures;
		k->structures = s->next;
		unlink_storage(s);
		wm_kosm_defer_id_destroy(s->id, after);
		free(s);
	}
}

struct wm_rt_storage *wm_rt_lookup(obj_handle_t buffer, uint64_t va)
{
	for (struct wm_rt_storage *s = *bucket(va); s; s = s->bucket_next)
		if (s->va == va && s->buffer == buffer)
			return s;
	return NULL;
}

static bool create_storage(struct wm_rt_storage *s, bool retry)
{
	struct kosm_create_as2 r = {
		.hdr = KOSM_HDR(KOSM_OP_CREATE_AS2, KOSM_WORDS(r), 0),
		.id = wm_kosm_alloc_id(true), .serial = wm_kosm_next_serial(),
		.size = kosm_u64_make(s->size), .type = s->type,
	};
	r.token_slot = wm_kosm_alloc_id(true);
	if (!r.id || !r.token_slot || !wm_kosm_ring_write(&r, sizeof(r))) {
		wm_kosm_free_id(r.id);
		wm_kosm_free_id(r.token_slot);
		return false;
	}
	uint32_t status = 0, token_status = 0;
	bool ok = wm_kosm_wait_value(r.id, r.serial, &s->resource_id, &status);
	ok &= wm_kosm_wait_value(r.token_slot, r.serial, &s->token, &token_status);
	wm_kosm_free_id(r.token_slot);
	if (!ok || status || token_status || !s->resource_id || !s->token) {
		// Even a budget failure reserves an empty id on the helper.
		uint64_t last = wm_kosm_last_commit();
		wm_kosm_defer_id_destroy(r.id, last);
		if (ok && retry && (status == KOSM_ERR_LIMIT || status == KOSM_ERR_NO_MEMORY)) {
			unsigned held = wm_kosm_let_go();
			bool done = wm_kosm_wait_queue(last, 10000);

			wm_kosm_take_again(held);
			if (done) {
				wm_kosm_reap();
				return create_storage(s, false);
			}
		}
		return false;
	}
	s->id = r.id;
	return true;
}

struct wm_rt_storage *wm_rt_allocate(struct wm_kosm_cb *cb, obj_handle_t buffer, uint64_t va,
				    uint64_t size, uint64_t span, uint32_t type, const struct wm_rt_storage *src)
{
	struct object *o = get(buffer, K_BUFFER);
	if (!o || o->u.kosm.subkind != WK_BUFFER || !span || span > size || !wm_rt_range(va, span, 256))
		return NULL;
	struct wm_kosm_obj *k = &o->u.kosm;
	uint64_t offset = va - k->gpu_address;
	if (offset >= k->size || span > k->size - offset || size > wm_rt_caps()->max_as_bytes)
		return NULL;
	struct wm_rt_storage *previous = wm_rt_lookup(buffer, va);
	if (previous && previous->type == type && previous->size == size && previous->span == span)
		return previous;
	// Never invalidate a source we still need to encode this operation.
	if (src && src->buffer == buffer && va < src->va + src->span && src->va < va + span)
		return NULL;

	struct wm_rt_storage *s = calloc(1, sizeof(*s));
	if (!s)
		return NULL;
	s->va = va;
	s->buffer = buffer;
	s->size = size;
	s->span = span;
	s->type = type;
	if (!create_storage(s, true)) {
		free(s);
		return NULL;
	}

	// Descending, disjoint application ranges. Appending to a pool and
	// sliding a window upwards both find the insertion point at its head.
	// In-place updates above use the address hash and skip the walk.
	struct wm_rt_storage **link = &k->structures;
	while (*link && (*link)->va >= va + span)
		link = &(*link)->next;
	while (*link && (*link)->va + (*link)->span > va) {
		struct wm_rt_storage *old = *link;
		*link = old->next;
		unlink_storage(old);
		old->next = cb->rt_replaced;
		cb->rt_replaced = old;
	}
	s->next = *link;
	*link = s;
	s->bucket_next = *bucket(va);
	*bucket(va) = s;
	return s;
}
