// SPDX-License-Identifier: MIT
#include <stdarg.h>
#include <stdio.h>
#include <time.h>
#include <unistd.h>

#include "wm_internal.h"
#include "kosm_records.h"
#include "ruxnwddm_escape.h"
#include "mac.h"

ULONG lens_keywords;

#define REGIONS 4096u
#define MOST_IDS (1u << 20)
#define WORK 65536u

_Atomic unsigned stand_in_scale = 40, mac_build_ms, mac_map_ms, mac_faults, mac_commits, mac_pipelines, mac_libraries, mac_regions, mac_ring_waits, mac_heaps, mac_textures, mac_destroyed, mac_region_asks, log_failed;
_Atomic uint64_t mac_blocked;
_Atomic bool mac_hangs, mac_gpu_hangs, mac_forgets;

CRITICAL_SECTION lock;

uint64_t GetTickCount64(void)
{
	struct timespec t;

	clock_gettime(CLOCK_MONOTONIC, &t);
	return (uint64_t)t.tv_sec * 1000 * stand_in_scale + (uint64_t)t.tv_nsec * stand_in_scale / 1000000 + 1000;
}
void Sleep(DWORD ms) { usleep(ms * 1000 / stand_in_scale + 1); }
BOOL SetEvent(HANDLE h) { atomic_store((_Atomic int *)h, 1); return TRUE; }

void pvg_log(const char *format, ...)
{
	char line[400];
	va_list args;

	va_start(args, format);
	vsnprintf(line, sizeof(line), format, args);
	va_end(args);
	if (strstr(line, "FAILED")) {
		if (atomic_fetch_add(&log_failed, 1) < 6)
			printf("     log: %s\n", line);
	}
}
void pvg_log_at(const void *site, const char *format, ...)
{
	va_list args;
	va_start(args, format);
	pvg_log(format, va_arg(args, const char *));
	va_end(args);
}
void wm_umd_line(const char *line) { (void)line; }
_Atomic bool process_ends;
bool wm_process_ending(void) { return process_ends; }
bool wm_open_device(void) { return wm_kosm_try_open(); }
void wm_trace_say(const char *kind, const char *what) { (void)kind, (void)what; }
bool wm_tracing(void) { return false; }
#ifdef BEFORE
void wm_gaps_lock(unsigned kind) { (void)kind; EnterCriticalSection(&lock); }
#else
void wm_gaps_lock(void) { EnterCriticalSection(&lock); }
#endif
bool wm_surface_wanted(const struct WMTTextureInfo *info) { (void)info; return false; }
bool wm_surface_acquire(const struct WMTTextureInfo *info, ULONG *h, ULONG64 *t, bool *i)
{ (void)info, (void)h, (void)t, (void)i; return false; }
void wm_surface_release(ULONG h) { (void)h; }

static void fault(const char *what, uint64_t a, uint64_t b)
{
	if (atomic_fetch_add(&mac_faults, 1) < 6)
		printf("     FAULT: %s %llu %llu\n", what, (unsigned long long)a, (unsigned long long)b);
}

static struct kosm_device_page *page;
static struct kosm_ctx_header *hdr;
static uint8_t *block;

static struct { uint8_t *va; uint64_t size; uint32_t serial; unsigned textures; uint64_t mapped; bool live, asked; } regions[REGIONS];
static pthread_mutex_t region_lock = PTHREAD_MUTEX_INITIALIZER;
static struct { _Atomic(int *) event; uint32_t slot; uint64_t value; } binds[1024];

// Written, read or already decoded, in ring order.
struct work { uint32_t op; uint64_t from, ready, value; uint32_t event, region, offset, size; uint64_t hash; };
static struct work work[WORK];
static unsigned work_first, work_count;
static uint8_t live[MOST_IDS];
static uint32_t slot_of[MOST_IDS], region_of[MOST_IDS];
static uint64_t last_commit;

static uint64_t fnv(const uint8_t *p, size_t n)
{
	uint64_t h = 0xcbf29ce484222325ull;

	while (n--)
		h = (h ^ *p++) * 0x100000001b3ull;
	return h;
}

static void answer(uint32_t id, uint32_t serial, uint64_t value)
{
	struct kosm_value_slot *s = (struct kosm_value_slot *)(block + hdr->values_offset) + id;

	s->value = value;
	s->status = 0;
	__atomic_store_n(&s->serial, serial, __ATOMIC_RELEASE);
	__atomic_fetch_add(&hdr->values_seq, 1, __ATOMIC_ACQ_REL);
}

static void made(uint32_t id)
{
	if (!id || id >= MOST_IDS || live[id])
		fault("an id made twice", id, 0);
	else
		live[id] = 1;
}

static void needs(uint32_t id, const char *what)
{
	if (id >= MOST_IDS || !live[id])
		fault(what, id, 0);
}

// A texture over a region's bytes keeps nothing: the region must outlive it.
static void texture_over(uint32_t id, uint32_t region)
{
	pthread_mutex_lock(&region_lock);
	if (region) {
		regions[region].textures++;
	} else {
		regions[region_of[id]].textures--;
	}
	region_of[id] = region;
	pthread_mutex_unlock(&region_lock);
}

static void raise_event(uint32_t slot, uint64_t value)
{
	uint64_t *e = (uint64_t *)(block + hdr->events_offset) + slot;

	if (__atomic_load_n(e, __ATOMIC_RELAXED) < value)
		__atomic_store_n(e, value, __ATOMIC_RELEASE);
}

static const uint8_t *bytes_of(const struct work *w, uint32_t size);

static void decode(const uint32_t *rec, uint64_t from)
{
	uint32_t op = kosm_hdr_op(rec[0]);
	struct work w = { .op = op, .from = from };

	switch (op) {
	case KOSM_OP_CREATE_TEXTURE: {
		const struct kosm_create_texture *t = (const void *)rec;
		made(t->id);
		mac_textures++;
		if (!(t->flags & KOSM_TEXTURE_HEAP) && t->memory.region < REGIONS)
			texture_over(t->id, t->memory.region);
		answer(t->id, t->serial, t->id + 7ull);
		return;
	}
	case KOSM_OP_CREATE_VIEW: {
		const struct kosm_create_view *v = (const void *)rec;
		needs(v->texture, "a view of no texture");
		made(v->id);
		answer(v->id, v->serial, v->id + 7ull);
		return;
	}
	case KOSM_OP_CREATE_SAMPLER: {
		const struct kosm_create_sampler *s = (const void *)rec;
		made(s->id);
		answer(s->id, s->serial, s->id + 7ull);
		return;
	}
	case KOSM_OP_CREATE_BUFFER: {
		const struct kosm_create_buffer *b = (const void *)rec;
		if (b->heap_id)
			needs(b->heap_id, "a buffer in no heap");
		made(b->id);
		answer(b->id, b->serial, ((uint64_t)(b->heap_id ? b->heap_id : b->id) << 32) + 0x4000 +
					 kosm_u64_get(b->offset));
		return;
	}
	case KOSM_OP_QUERY_AS_SIZES2: {
		const struct kosm_query_as_sizes2 *q = (const void *)rec;
		struct work g = { .region = q->geometries.region, .offset = q->geometries.offset };
		const struct kosm_as_geometry *first = q->count ? (const void *)bytes_of(&g, sizeof(*first)) : NULL;
		for (int i = 0; i < 3; i++)
			answer(q->slot[i], q->serial, 4096 + 256ull * (first ? first->primitives : 0));
		return;
	}
	case KOSM_OP_CREATE_AS2: {
		const struct kosm_create_as2 *a = (const void *)rec;
		made(a->id);
		answer(a->token_slot, a->serial, a->id + 9ull);
		answer(a->id, a->serial, a->id + 7ull);
		return;
	}
	case KOSM_OP_CREATE_LIBRARY: {
		const struct kosm_create_library *l = (const void *)rec;
		made(l->id);
		mac_libraries++;
		w.region = l->blob.region;
		w.offset = l->blob.offset;
		w.size = l->size;
		w.hash = l->hash_lo | (uint64_t)l->hash_hi << 32;
		break;
	}
	case KOSM_OP_CREATE_RENDER_PIPELINE:
	case KOSM_OP_CREATE_COMPUTE_PIPELINE:
		made(rec[1]);
		mac_pipelines++;
		w.ready = GetTickCount64() + mac_build_ms;
		break;
	case KOSM_OP_CREATE_SYNC: {
		const struct kosm_create_sync *s = (const void *)rec;
		made(s->id);
		slot_of[s->id] = s->slot;
		return;
	}
	case KOSM_OP_DESTROY:
		needs(rec[1], "what is not there destroyed");
		live[rec[1]] = 0;
		mac_destroyed++;
		if (region_of[rec[1]])
			texture_over(rec[1], 0);
		return;
	case KOSM_OP_EVENT_SET: {
		const struct kosm_event_set *e = (const void *)rec;
		needs(e->event, "no event set");
		raise_event(slot_of[e->event], kosm_u64_get(e->value));
		return;
	}
	case KOSM_OP_QUEUE_SIGNAL: {
		const struct kosm_queue_event *e = (const void *)rec;
		needs(e->event, "no event signalled");
		w.event = slot_of[e->event];
		w.value = kosm_u64_get(e->value);
		break;
	}
	case KOSM_OP_COMMIT: {
		const struct { struct kosm_commit c; struct kosm_ref ref; } *c = (const void *)rec;
		w.value = kosm_u64_get(c->c.commit_no);
		if (w.value != last_commit + 1)
			fault("commits out of order", last_commit, w.value);
		last_commit = w.value;
		w.region = c->ref.region;
		w.offset = c->ref.offset;
		break;
	}
	case KOSM_OP_QUEUE_WAIT:
		return;
	case KOSM_OP_CREATE_HEAP:
		mac_heaps++;
		made(rec[1]);
		return;
	case KOSM_OP_CREATE_FUNCTION:
	case KOSM_OP_CREATE_DEPTH_STENCIL:
	case KOSM_OP_CREATE_ARGUMENT_TABLE:
	case KOSM_OP_CREATE_COUNTER_HEAP:
		made(rec[1]);
		return;
	default:
		fault("an unknown record", op, from);
		return;
	}
	if (work_count == WORK) {
		fault("too much work", 0, 0);
		return;
	}
	work[(work_first + work_count++) % WORK] = w;
}

static const uint8_t *bytes_of(const struct work *w, uint32_t size)
{
	const uint8_t *p = NULL;

	pthread_mutex_lock(&region_lock);
	if (w->region < REGIONS && regions[w->region].live && w->offset + (uint64_t)size <= regions[w->region].size)
		p = regions[w->region].va + w->offset;
	pthread_mutex_unlock(&region_lock);
	if (!p)
		fault("bytes in no region", w->region, w->offset);
	return p;
}

static void finish(const struct work *w)
{
	const uint8_t *p;

	if (mac_gpu_hangs && w->op != KOSM_OP_CREATE_LIBRARY)
		return;
	switch (w->op) {
	case KOSM_OP_CREATE_LIBRARY:
		p = bytes_of(w, w->size);
		if (p && fnv(p, w->size) != w->hash)
			fault("a library's bytes were written over", w->region, w->offset);
		break;
	case KOSM_OP_COMMIT:
		p = bytes_of(w, 8);
		if (p && kosm_hdr_op(*(const uint32_t *)p) != KOSM_OP_S_BEGIN)
			fault("a stream was written over", w->region, w->offset);
		mac_commits++;
		__atomic_store_n(&hdr->completed[0], w->value, __ATOMIC_RELEASE);
		break;
	case KOSM_OP_QUEUE_SIGNAL:
		raise_event(w->event, w->value);
		break;
	default:
		break;
	}
}

static bool pass(void)
{
	bool busy = false, mapping = false;
	uint64_t now = GetTickCount64(), head, tail = hdr->ring_tail;

	if (now >= mac_blocked) {
		head = __atomic_load_n(&hdr->ring_head, __ATOMIC_ACQUIRE);
		pthread_mutex_lock(&region_lock);
		for (unsigned i = 1; i < REGIONS; i++) {
			struct kosm_region_slot *s = (struct kosm_region_slot *)(block + hdr->regions_offset) + i;

			if (!regions[i].asked || mac_forgets)
				continue;
			// Beside the ring, which then rests, as this program's records may name it.
			if (regions[i].size >= 8u << 20 && !regions[i].mapped)
				regions[i].mapped = now + mac_map_ms;
			if (regions[i].mapped > now) {
				mapping = true;
				continue;
			}
			regions[i].asked = false;
			s->gpu_base = (((uint64_t)MOST_IDS + i) << 32) + 16384;	// no better aligned than a page
			s->status = 0;
			__atomic_store_n(&s->serial, regions[i].serial, __ATOMIC_RELEASE);
			__atomic_fetch_add(&hdr->values_seq, 1, __ATOMIC_ACQ_REL);
			busy = true;
		}
		pthread_mutex_unlock(&region_lock);
		while (tail < head && !mapping) {
			const uint32_t *rec = (const void *)(block + hdr->ring_offset + tail % hdr->ring_size);
			uint32_t words = kosm_hdr_words(rec[0]), copy[256];

			busy = true;
			if (!words) {
				tail += hdr->ring_size - tail % hdr->ring_size;
				continue;
			}
			memcpy(copy, rec, words * 4);
			decode(copy, tail);
			tail += words * 4;
		}
		__atomic_store_n(&hdr->ring_tail, tail, __ATOMIC_RELEASE);
	} else {
		busy = true;
	}
	while (work_count && work[work_first].ready <= now) {
		struct work w = work[work_first];

		work_first = (work_first + 1) % WORK;
		work_count--;
		finish(&w);
		busy = true;
	}
	__atomic_store_n(&hdr->consumed, work_count ? work[work_first].from : tail, __ATOMIC_RELEASE);
	for (unsigned i = 0; i < 1024; i++) {
		int *event = atomic_load(&binds[i].event);

		if (event && __atomic_load_n((uint64_t *)(block + hdr->events_offset) + binds[i].slot,
					     __ATOMIC_ACQUIRE) >= binds[i].value) {
			SetEvent(event);
			atomic_store(&binds[i].event, NULL);
		}
	}
	return busy;
}

// What wakes the real one: something to read, or work that is done.
static bool woken(void)
{
	bool asked = false;

	pthread_mutex_lock(&region_lock);
	for (unsigned i = 1; i < REGIONS && !mac_forgets; i++)
		asked |= regions[i].asked;
	pthread_mutex_unlock(&region_lock);
	return asked || __atomic_load_n(&hdr->ring_head, __ATOMIC_ACQUIRE) != hdr->ring_tail ||
	       (work_count && work[work_first].ready <= GetTickCount64());
}

static void *helper(void *unused)
{
	while (!mac_hangs) {
		// As the real one: asleep only while it sleeps, not while it works on.
		if (woken())
			__atomic_store_n(&page->helper_sleeping, 0, __ATOMIC_RELEASE);
		bool busy = pass();

		__atomic_store_n(&page->helper_sleeping, !busy, __ATOMIC_RELEASE);
		if (!busy || GetTickCount64() < mac_blocked)
			usleep(20);
	}
	__atomic_store_n(&page->helper_sleeping, 0, __ATOMIC_RELEASE);
	return unused;
}

static bool come(const struct ruxnwddm_escape_kosm_wait *w)
{
	switch (w->what) {
	case KOSM_WAIT_QUEUE: return __atomic_load_n(&hdr->completed[0], __ATOMIC_ACQUIRE) >= w->value;
	case KOSM_WAIT_VALUE: return __atomic_load_n(&hdr->values_seq, __ATOMIC_ACQUIRE) > w->value;
	case KOSM_WAIT_CONSUMED: return __atomic_load_n(&hdr->consumed, __ATOMIC_ACQUIRE) >= w->value;
	default: return __atomic_load_n((uint64_t *)(block + hdr->events_offset) + w->index, __ATOMIC_ACQUIRE) >= w->value;
	}
}

bool pvg_kmt_kosm_escape(unsigned command, void *buf, unsigned size, LONG *status)
{
	(void)size;
	if (status)
		*status = 0;
	switch (command) {
	case RUXNWDDM_ESCAPE_KOSM_OPEN: {
		struct ruxnwddm_escape_kosm_open *o = buf;
		uint32_t at = 16384;

		block = calloc(1, 32u << 20);
		hdr = (void *)block;
		page = calloc(1, 16384);
		hdr->ring_offset = at, hdr->ring_size = o->ring_size, at += o->ring_size;
		hdr->values_offset = at, hdr->values_count = o->values_count, at += o->values_count * 16;
		hdr->events_offset = at, hdr->events_count = o->events_count, at += o->events_count * 8;
		hdr->regions_offset = at, hdr->regions_count = REGIONS;
		page->caps.features = KOSM_FEATURE_RAY_QUERY;
		page->caps.features2 = KOSM_FEATURE2_RT_V2 | KOSM_FEATURE2_RT_RENDER;
		*(struct kosm_rt_caps *)((uint8_t *)page + KOSM_RT_CAPS_OFFSET) = (struct kosm_rt_caps){
			.bytes = sizeof(struct kosm_rt_caps), .max_geometries = 1024, .max_instances = 1024,
			.max_primitives = 1 << 20, .vertex_formats = ~0ull, .max_as_bytes = 1ull << 32,
		};
		o->version = KOSM_VERSION;
		o->ctx_index = o->open_serial = o->block_size = 1;
		o->block_va = (uintptr_t)block;
		o->device_va = (uintptr_t)page;
		pthread_t t;
		pthread_create(&t, NULL, helper, NULL);
		pthread_detach(t);
		return true;
	}
	case RUXNWDDM_ESCAPE_KOSM_REGION: {
		struct ruxnwddm_escape_kosm_region *r = buf;
		unsigned i = 1;

		pthread_mutex_lock(&region_lock);
		while (i < REGIONS && regions[i].live)
			i++;
		if (i < REGIONS) {
			regions[i].va = malloc(r->size);
			regions[i].size = r->size;
			regions[i].mapped = 0;
			regions[i].live = regions[i].asked = true;
			mac_regions++;
			mac_region_asks++;
			r->serial = ++regions[i].serial;
			r->region = i;
			r->user_va = (uintptr_t)regions[i].va;
		}
		pthread_mutex_unlock(&region_lock);
		return i < REGIONS;
	}
	case RUXNWDDM_ESCAPE_KOSM_REGION_FREE: {
		struct ruxnwddm_escape_kosm_region_free *r = buf;

		pthread_mutex_lock(&region_lock);
		if (!regions[r->region].live || regions[r->region].serial != r->serial)
			fault("a region freed twice", r->region, r->serial);
		else
			free(regions[r->region].va), mac_regions--;
		// The Mac reads this before what is still in the context's ring.
		if (regions[r->region].textures)
			fault("a region freed under its texture", r->region, r->serial);
		regions[r->region].textures = 0;
		regions[r->region].live = regions[r->region].asked = false;
		pthread_mutex_unlock(&region_lock);
		return true;
	}
	case RUXNWDDM_ESCAPE_KOSM_WAIT: {
		const struct ruxnwddm_escape_kosm_wait *w = buf;
		uint64_t end = GetTickCount64() + (uint64_t)w->timeout_ns / 1000000;
		mac_ring_waits += w->what == KOSM_WAIT_CONSUMED;

		while (!come(w)) {
			if (GetTickCount64() >= end) {
				if (status)
					*status = 0x102;
				return false;
			}
			usleep(20);
		}
		return true;
	}
	case RUXNWDDM_ESCAPE_KOSM_EVENT_BIND: {
		const struct ruxnwddm_escape_kosm_event_bind *b = buf;

		pthread_mutex_lock(&region_lock);
		for (unsigned i = 0; i < 1024; i++)
			if (!atomic_load(&binds[i].event)) {
				binds[i].slot = b->index;
				binds[i].value = b->value;
				atomic_store(&binds[i].event, (int *)(uintptr_t)b->event_handle);
				break;
			}
		pthread_mutex_unlock(&region_lock);
		return true;
	}
	default:
		return true;
	}
}

void mac_start(void)
{
	InitializeCriticalSection(&lock);
	EnterCriticalSection(&lock);
	if (!wm_open_device())
		fault("no context", 0, 0);
	LeaveCriticalSection(&lock);
}

unsigned mac_large_regions(void)
{
	unsigned n = 0;

	pthread_mutex_lock(&region_lock);
	for (unsigned i = 1; i < REGIONS; i++)
		n += regions[i].live && regions[i].size != 4u << 20 && regions[i].size != 16u << 20;
	pthread_mutex_unlock(&region_lock);
	return n;
}

void mac_check_quiet(void)
{
	for (unsigned i = 0; i < 20000; i++) {
		EnterCriticalSection(&lock);
		wm_kosm_publish();
		bool quiet = __atomic_load_n(&hdr->consumed, __ATOMIC_ACQUIRE) == hdr->ring_head &&
			     wm_kosm_completed() == wm_kosm_last_commit();
		LeaveCriticalSection(&lock);
		if (quiet)
			return;
		usleep(500);
	}
	fault("work left over", hdr->ring_head, hdr->consumed);
}
