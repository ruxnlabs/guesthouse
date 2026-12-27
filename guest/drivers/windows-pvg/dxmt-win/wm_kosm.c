// SPDX-License-Identifier: MIT
//
// Kosmodrom BAR 4 transport for winemetal.dll: context open, ring/doorbell,
// waits, guest slabs, staging ring, and reaping.

#include "wm_internal.h"
#include "wm_kosm.h"
#include "wm_kosm_sync.h"
#include "wm_kosm_timeout.h"
#include "wm_kosm_stall.h"
#include "wm_kosm_stage.h"
#include "ruxnwddm_escape.h"
#include "wm_kosm_open.h"

#ifdef _WIN64
#define SLAB_BYTES		(16u << 20)
#define STREAM_SLAB_BYTES	(4u << 20)
#define STAGE_BYTES		(4u << 20)
#else
#define SLAB_BYTES		(4u << 20)
#define STREAM_SLAB_BYTES	(1u << 20)
#define STAGE_BYTES		(1u << 20)
#endif
#define STREAM_CHUNK_BYTES	(256u << 10)
// Separate large, aligned heaps from small buffer and stream traffic.
// Four 8 MiB slices plus room for aligning the region's GPU address.
#define HEAP_SLAB_BYTES		(36u << 20)
#define MOST_HEAP_SLABS		8u
#define HEAP_IDLE_MS		3000u
#define MOST_SLABS		256u
#define MOST_FREE_BLOCKS	1024u
#define RING_LOOK_MS		10u
// Larger regions the Mac may map on a thread of its own (from 8 MiB on, now).
#define REGION_AT_ONCE		(4u << 20)

struct slab_block {
	uint32_t offset;
	uint32_t length;
};

struct wm_kosm_slab {
	bool used;
	bool streams;
	uint64_t empty_since;
	uint32_t region_id;
	uint32_t region_serial;
	uint32_t size;
	uint64_t gpu_base;
	uint8_t *va;
	struct slab_block free[MOST_FREE_BLOCKS];
	unsigned free_count;
};

enum retire_kind {
	RETIRE_ID,
	RETIRE_SLAB_BLOCK,
	RETIRE_REGION,
};

struct retire_item {
	enum retire_kind kind;
	bool pending_heap;
	uint64_t after_commit;
	uint32_t id;
	uint32_t serial;
	struct wm_kosm_slab *slab;
	uint32_t offset;
	uint32_t length;
};

// Whether this process has its context: set once, by wm_kosm_try_open.
static bool connected;

static const struct kosm_device_page *dp;
static struct kosm_ctx_header *hdr;
static volatile uint32_t *doorbell;
static uint8_t *ring;
static uint32_t ring_size, ring_mask;
static struct kosm_value_slot *values;
static volatile uint64_t *events;
static uint32_t values_count, events_count;

static uint64_t ring_head, cached_tail, next_commit_no;
static uint64_t published;	// what the Mac was told of the ring
static uint64_t destroys_end;	// in the ring, of the last object told to go
static unsigned uncommitted_work_cbs;
static uint32_t vs_table_id, fs_table_id, cs_table_id, os_table_id, ms_table_id;
static uint32_t resolve_fence_id, kosm_version;
static uint32_t kosm_ctx_index, kosm_open_serial;
static struct wm_kosm_wait_ctx_queue pending_ctx_waits;
static uint32_t kosm_timeout_cached_ms;

uint32_t wm_kosm_timeout_ms(void)
{
	uint32_t ms = __atomic_load_n(&kosm_timeout_cached_ms, __ATOMIC_ACQUIRE);

	if (ms)
		return ms;
	char buf[32];
	DWORD n = GetEnvironmentVariableA("RUXN_KOSM_TIMEOUT_MS", buf, sizeof(buf));

	ms = (n > 0 && n < sizeof(buf)) ? wm_kosm_parse_timeout_ms(buf) : WM_KOSM_TIMEOUT_DEFAULT_MS;
	__atomic_store_n(&kosm_timeout_cached_ms, ms, __ATOMIC_RELEASE);
	return ms;
}

static uint32_t next_event_slot;

static struct wm_kosm_slab slabs[MOST_SLABS];
static struct retire_item *retires;
static unsigned heap_slabs;
static uint64_t next_slab_check;
static bool slabs_empty;	// some may be
static unsigned retire_count, retire_cap;
static uint64_t retire_earliest = UINT64_MAX;

static uint32_t stage_region_id, stage_region_serial;
static uint8_t *stage_va;
static struct wm_stage stage = { .size = STAGE_BYTES };

static ULONG64 align_up_u64(ULONG64 v, ULONG64 a)
{
	return (v + a - 1) & ~(a - 1);
}

uint64_t wm_kosm_working_set(void)
{
	return dp ? dp->caps.recommended_working_set : (8ull << 30);
}

uint64_t wm_kosm_allocated_bytes(void)
{
	return hdr ? __atomic_load_n(&hdr->allocated_bytes, __ATOMIC_RELAXED) : 0;
}

uint64_t wm_kosm_completed(void)
{
	return hdr ? __atomic_load_n(&hdr->completed[0], __ATOMIC_ACQUIRE) : 0;
}

uint64_t wm_kosm_last_commit(void)
{
	return __atomic_load_n(&next_commit_no, __ATOMIC_ACQUIRE);
}

static struct wm_commits commits;
static uint32_t waits_ahead;	// written since the last commit
static LONG gpu_lost, stall_looking;

// Under the lock, as all that writes to the ring.
uint64_t wm_kosm_next_commit_no(void)
{
	uint64_t no = next_commit_no + 1;

	wm_commit_begin(&commits, no, waits_ahead);
	waits_ahead = 0;
	__atomic_store_n(&next_commit_no, no, __ATOMIC_RELEASE);
	return no;
}

void wm_kosm_note_commit(uint64_t commit_no)
{
	wm_commit_written(&commits, commit_no, ring_head);
}

// False once the Mac refused the context or a commit never ended. From then on
// nothing more reaches the ring, and memory of unfinished work is not reused.
static bool ring_usable(void)
{
	return !__atomic_load_n(&gpu_lost, __ATOMIC_ACQUIRE) &&
	       __atomic_load_n(&hdr->state, __ATOMIC_ACQUIRE) == KOSM_STATE_OK;
}

// Look every second or so while waiting for the Mac or its GPU. True: this
// process's GPU work is lost, and no value of unfinished work may be reported.
bool wm_kosm_gpu_lost(void)
{
	static struct wm_stall stall;
	static uint32_t limit_ms;

	if (!hdr)
		return false;
	if (!ring_usable())
		return true;
	if (InterlockedExchange(&stall_looking, 1))
		return false;
	if (!limit_ms) {
		// Higher for a program whose GPU work takes longer (BUILDING.md).
		char text[32];
		DWORD n = GetEnvironmentVariableA("RUXN_GPU_LOSS_MS", text, sizeof(text));

		limit_ms = wm_kosm_parse_ms(n && n < sizeof(text) ? text : NULL, WM_STALL_LIMIT_MS);
	}
	uint64_t last = wm_kosm_last_commit(), completed = wm_kosm_completed();
	uint64_t consumed = __atomic_load_n(&hdr->consumed, __ATOMIC_ACQUIRE);
	uint64_t head = __atomic_load_n(&hdr->ring_head, __ATOMIC_ACQUIRE);
	enum wm_stall_answer stalled = wm_stall_look(&stall, GetTickCount64(), completed, last, consumed, head,
						     &commits, limit_ms);

	if (stalled)
		__atomic_store_n(&gpu_lost, 1, __ATOMIC_RELEASE);
	InterlockedExchange(&stall_looking, 0);
	if (stalled == WM_STALL_GPU)
		pvg_log("FAILED: command buffer %llu of %llu did not end in %u ms (RUXN_GPU_LOSS_MS); no more work is handed over",
			(unsigned long long)completed + 1, (unsigned long long)last, limit_ms);
	else if (stalled == WM_STALL_HELPER)
		pvg_log("FAILED: the Mac's helper hangs: at %llu of %llu in the ring for %u s, command buffer %llu of %llu done; no more work is handed over",
			(unsigned long long)consumed, (unsigned long long)head, WM_HELPER_LIMIT_MS / 1000,
			(unsigned long long)completed, (unsigned long long)last);
	return stalled;
}

bool wm_kosm_has_uncommitted_work(void)
{
	return __atomic_load_n(&uncommitted_work_cbs, __ATOMIC_ACQUIRE) != 0;
}

uint64_t wm_kosm_destroy_commit_no(void)
{
	return wm_kosm_last_commit() + (wm_kosm_has_uncommitted_work() ? 1u : 0u);
}

void wm_kosm_uncommitted_inc(void)
{
	__atomic_fetch_add(&uncommitted_work_cbs, 1u, __ATOMIC_RELEASE);
}

void wm_kosm_uncommitted_dec(void)
{
	unsigned cur = __atomic_load_n(&uncommitted_work_cbs, __ATOMIC_ACQUIRE);

	while (cur > 0) {
		if (__atomic_compare_exchange_n(&uncommitted_work_cbs, &cur, cur - 1u,
						false, __ATOMIC_ACQ_REL, __ATOMIC_RELAXED))
			break;
	}
}

uint32_t wm_kosm_vs_table(void) { return vs_table_id; }
uint32_t wm_kosm_fs_table(void) { return fs_table_id; }
uint32_t wm_kosm_cs_table(void) { return cs_table_id; }
uint32_t wm_kosm_os_table(void) { return os_table_id; }
uint32_t wm_kosm_ms_table(void) { return ms_table_id; }
uint32_t wm_kosm_resolve_fence(void) { return resolve_fence_id; }
const struct kosm_device_page *wm_kosm_device_page(void) { return connected ? dp : NULL; }
uint32_t wm_kosm_version(void) { return kosm_version; }

bool wm_kosm_context_identity(uint32_t *ctx_out, uint32_t *serial_out,
			      uint32_t *epoch_out, uint32_t *features_out)
{
	if (!connected || !dp || !kosm_open_serial)
		return false;
	if (ctx_out)
		*ctx_out = kosm_ctx_index;
	if (serial_out)
		*serial_out = kosm_open_serial;
	if (epoch_out)
		*epoch_out = __atomic_load_n(&dp->helper_epoch, __ATOMIC_ACQUIRE);
	if (features_out)
		*features_out = dp->caps.features;
	return true;
}

bool wm_kosm_queue_wait_ctx(uint32_t producer_ctx, uint32_t producer_queue,
			    uint32_t producer_open_serial, uint64_t commit_no)
{
	if (!connected || !dp || !(dp->caps.features & KOSM_FEATURE_QUEUE_WAIT_CTX))
		return false;
	return wm_kosm_wait_ctx_push(&pending_ctx_waits, kosm_ctx_index, kosm_open_serial,
				     producer_ctx, producer_queue, producer_open_serial,
				     commit_no);
}

unsigned wm_kosm_drain_wait_ctx(struct wm_kosm_wait_ctx_entry *out, unsigned max)
{
	unsigned n = pending_ctx_waits.count;

	if (!n)
		return 0;
	if (n > max)
		n = max;
	memcpy(out, pending_ctx_waits.items, n * sizeof(*out));
	if (n < pending_ctx_waits.count)
		memmove(pending_ctx_waits.items, pending_ctx_waits.items + n,
			(pending_ctx_waits.count - n) * sizeof(*out));
	pending_ctx_waits.count -= n;
	return n;
}

static wm_kosm_surface_commit_fn surface_commit_notify;
static LONG any_mesh_used;

bool wm_kosm_any_mesh_used(void)
{
	return __atomic_load_n(&any_mesh_used, __ATOMIC_ACQUIRE) != 0;
}

void wm_kosm_note_mesh_used(void)
{
	__atomic_store_n(&any_mesh_used, 1, __ATOMIC_RELEASE);
}

void wm_kosm_set_surface_commit_notify(wm_kosm_surface_commit_fn fn)
{
	__atomic_store_n(&surface_commit_notify, fn, __ATOMIC_RELEASE);
}

void wm_kosm_notify_surface_commit(uint64_t surface_token, bool is_write, uint64_t commit_no)
{
	wm_kosm_surface_commit_fn fn = __atomic_load_n(&surface_commit_notify, __ATOMIC_ACQUIRE);
	uint32_t ctx = 0, serial = 0, epoch = 0, features = 0;

	if (!fn || !surface_token || !commit_no)
		return;
	if (!wm_kosm_context_identity(&ctx, &serial, &epoch, &features))
		return;
	fn(surface_token, is_write ? 1 : 0, ctx, serial, epoch, features, commit_no);
}

bool wm_kosm_mark_surface_commit(uint64_t surface_token, uint64_t commit_no)
{
	struct ruxnwddm_escape_kosm_surface_commit req;
	LONG st = 0;

	if (!connected || !dp || !(dp->caps.features & KOSM_FEATURE_SHOW_WAIT) ||
	    !surface_token || !commit_no)
		return false;
	memset(&req, 0, sizeof(req));
	req.surface_token = surface_token;
	req.commit_no = commit_no;
	req.queue = 0;
	return pvg_kmt_kosm_escape(RUXNWDDM_ESCAPE_KOSM_SURFACE_COMMIT, &req, sizeof(req), &st) &&
	       st >= 0;
}

uint32_t wm_kosm_alloc_event_slot(void)
{
	uint32_t usable = events_count > KOSM_GATE_SLOTS ? events_count - KOSM_GATE_SLOTS : events_count;

	if (!usable)
		return UINT32_MAX;
	return (next_event_slot++) % usable;
}

bool wm_kosm_has_error(char *why, size_t size)
{
	uint32_t st;

	if (!hdr)
		return false;
	st = __atomic_load_n(&hdr->state, __ATOMIC_ACQUIRE);
	if (ring_usable())
		return false;
	if (why && size)
		snprintf(why, size, "kosm context state %u error %u op 0x%x detail %u",
			 st, hdr->error, hdr->error_op, hdr->error_detail);
	return true;
}

void wm_kosm_publish(void)
{
	struct ruxnwddm_escape_kosm_doorbell db;

	if (!hdr)
		return;
	published = ring_head;
	__atomic_store_n(&hdr->ring_head, ring_head, __ATOMIC_RELEASE);
	__atomic_thread_fence(__ATOMIC_SEQ_CST);
	if (dp && __atomic_load_n(&dp->helper_sleeping, __ATOMIC_RELAXED) != 0) {
		if (doorbell) {
			*doorbell = 1;
		} else {
			memset(&db, 0, sizeof(db));
			pvg_kmt_kosm_escape(RUXNWDDM_ESCAPE_KOSM_DOORBELL, &db, sizeof(db), NULL);
		}
	}
}

// Sleeps for ms at most, or until what is asked for has come. False: the kernel
// does not let this process wait any more. Then nothing of it will be heard.
static bool sleep_for(uint32_t what, uint64_t value, uint32_t ms)
{
	struct ruxnwddm_escape_kosm_wait w;
	LONG st = 0;

	memset(&w, 0, sizeof(w));
	w.what = what;
	w.value = value;
	w.timeout_ns = ms * 1000000LL;
	if (pvg_kmt_kosm_escape(RUXNWDDM_ESCAPE_KOSM_WAIT, &w, sizeof(w), &st) || st == 0x00000102L /* STATUS_TIMEOUT */)
		return true;
	if (ring_usable() && !InterlockedExchange(&gpu_lost, 1))
		pvg_log("FAILED: no way to wait for the Mac (status 0x%08lx); no more work is handed over",
			(unsigned long)st);
	return false;
}

static bool ring_has(uint32_t bytes)
{
	if (ring_size - (ring_head - cached_tail) >= bytes)
		return true;
	cached_tail = __atomic_load_n(&hdr->ring_tail, __ATOMIC_ACQUIRE);
	return ring_size - (ring_head - cached_tail) >= bytes;
}

// What an operation may write without having to wait for room with the lock
// held. Clearing up behind finished work leaves more than that, so that the
// next operation need not wait for it.
static bool ring_has_most(void) { return !ring_usable() || ring_has(ring_size / 4); }
bool wm_kosm_ring_spare(void) { return !ring_usable() || ring_has(ring_size / 2); }

// The kernel wakes only when records are encoded, which a pipeline build holds
// back, but room comes when they are read. The Mac does that in far less time
// than a sleep takes, so look for a millisecond first.
static bool ring_read_soon(uint64_t until)
{
	LARGE_INTEGER start, now, second;

	QueryPerformanceFrequency(&second);
	QueryPerformanceCounter(&start);
	do {
		for (unsigned i = 0; i < 50; i++) {
			if (__atomic_load_n(&hdr->ring_tail, __ATOMIC_ACQUIRE) >= until)
				return true;
			YieldProcessor();
		}
		QueryPerformanceCounter(&now);
	} while ((now.QuadPart - start.QuadPart) * 1000 < second.QuadPart);
	return false;
}

// The Mac reads the kernel's ring, with the regions that go, before this one.
// So a region goes only when the Mac has read of all objects that went before
// it: a texture may lie on it.
static bool destroys_read(void)
{
	if (destroys_end > published)
		wm_kosm_publish();
	return !ring_usable() || __atomic_load_n(&hdr->ring_tail, __ATOMIC_ACQUIRE) >= destroys_end;
}

// winemetal's one lock is let go while a thread sleeps for the Mac. That can
// take as long as a pipeline build, minutes, and the other threads have work of
// their own. Whoever calls something that waits must bear that others make,
// free and commit meanwhile. Only the opening of the context keeps the lock:
// there is nothing the others could do before.
unsigned wm_kosm_let_go(void)
{
	unsigned held = connected ? (unsigned)lock.RecursionCount : 0;

	for (unsigned i = 0; i < held; i++)
		LeaveCriticalSection(&lock);
	return held;
}

static void ring_make_room(void)
{
	while (!ring_has_most()) {
		uint64_t until = ring_head - (ring_size - ring_size / 4);

		wm_kosm_publish();
		unsigned held = wm_kosm_let_go();
		bool go_on = ring_read_soon(until) ||
			     (!wm_kosm_gpu_lost() && sleep_for(KOSM_WAIT_CONSUMED, until, RING_LOOK_MS));

		for (unsigned i = 0; i < held; i++)
			EnterCriticalSection(&lock);
		if (!go_on)
			break;
	}
}

void wm_kosm_take_again(unsigned held)
{
	for (unsigned i = 0; i < held; i++)
		EnterCriticalSection(&lock);
	if (held)
		ring_make_room();
}

// What several threads miss at the same moment one of them makes. The others
// wait for that, with the lock let go, and so look again after this call.
static SRWLOCK making[MAKE_KINDS] = { [0 ... MAKE_KINDS - 1] = SRWLOCK_INIT };

void wm_kosm_make_begin(enum wm_kosm_shared what)
{
	if (TryAcquireSRWLockExclusive(&making[what]))
		return;
	unsigned held = wm_kosm_let_go();

	AcquireSRWLockExclusive(&making[what]);
	wm_kosm_take_again(held);
}

void wm_kosm_make_end(enum wm_kosm_shared what)
{
	ReleaseSRWLockExclusive(&making[what]);
}

// The lock for whatever writes to the ring. Room is made before anything is
// begun: records that belong together, as a commit and its signals, are then
// written without letting go in between.
void wm_kosm_lock(void)
{
	EnterCriticalSection(&lock);
	if (connected && lock.RecursionCount == 1)
		ring_make_room();
}

// Only for one operation that writes more than wm_kosm_lock made room for.
static bool ring_wait_room(uint32_t need)
{
	if (need > ring_size)
		return false;
	uint64_t until = ring_head - (ring_size - need);

	wm_kosm_publish();
	// A record left out here may be the signal a fence waits for, or a commit
	// whose number is given out. So wait while the Mac and the GPU get on, and
	// after that write nothing at all.
	while (!ring_read_soon(until))
		if (wm_kosm_gpu_lost() || !sleep_for(KOSM_WAIT_CONSUMED, until, RING_LOOK_MS))
			return false;
	return ring_has(need);
}

bool wm_kosm_ring_write(const void *rec, uint32_t bytes)
{
	uint32_t idx;

	if (!hdr || !bytes || (bytes & 3) || bytes > ring_size / 2)
		return false;
	if (!ring_usable())
		return false;
	idx = (uint32_t)(ring_head & ring_mask);
	uint32_t pad_bytes = bytes > ring_size - idx ? ring_size - idx : 0;

	if (!ring_has(pad_bytes + bytes) && !ring_wait_room(pad_bytes + bytes))
		return false;
	if (pad_bytes) {
		*(uint32_t *)(ring + idx) = KOSM_HDR(KOSM_OP_PAD, 0, 0);
		if (pad_bytes > 4)
			memset(ring + idx + 4, 0, pad_bytes - 4);
		ring_head += pad_bytes;
	}
	memcpy(ring + (ring_head & ring_mask), rec, bytes);
	ring_head += bytes;
	uint32_t op = kosm_hdr_op(*(const uint32_t *)rec);
	if (op == KOSM_OP_QUEUE_WAIT || op == KOSM_OP_QUEUE_WAIT_CTX || op == KOSM_OP_QUEUE_WAIT_GATE)
		waits_ahead++;
	else if (op == KOSM_OP_DESTROY)
		destroys_end = ring_head;
	// In a long row of creates or of what goes, the Mac reads beside it.
	if (ring_head - published >= ring_size / 8)
		wm_kosm_publish();
	return true;
}

static bool wait_answer(const struct kosm_value_slot *slot, uint32_t id, uint32_t serial, uint64_t asked)
{
	struct wm_reply reply = {0};

	while (__atomic_load_n(&slot->serial, __ATOMIC_ACQUIRE) != serial) {
		uint64_t seq = __atomic_load_n(&hdr->values_seq, __ATOMIC_ACQUIRE);
		bool read = __atomic_load_n(&hdr->ring_tail, __ATOMIC_ACQUIRE) >= asked;

		if (__atomic_load_n(&slot->serial, __ATOMIC_ACQUIRE) == serial)
			break;
		if (wm_kosm_gpu_lost())
			return false;
		// Unread, it waits for the Mac, on which wm_kosm_gpu_lost has an eye.
		if (read && wm_reply_late(&reply, GetTickCount64(), true, wm_kosm_timeout_ms())) {
			pvg_log("FAILED: kosm wait_value id=%u: read, and no answer after %llu ms", id,
				(unsigned long long)reply.due_ms);
			return false;
		}
		if (!sleep_for(KOSM_WAIT_VALUE, seq, 1000))
			return false;
	}
	return true;
}

// The Mac's answer to the record written last. Lets the lock go while it sleeps.
bool wm_kosm_wait_value(uint32_t id, uint32_t serial, uint64_t *val_out, uint32_t *status_out)
{
	const struct kosm_value_slot *slot;
	bool here = false;

	if (!hdr || id >= values_count)
		return false;
	slot = &values[id];
	wm_kosm_publish();
	for (unsigned i = 0; i < 400 && !here; i++) {
		here = __atomic_load_n(&slot->serial, __ATOMIC_ACQUIRE) == serial;
		if (!here && !ring_usable())
			return false;
		if (!here)
			YieldProcessor();
	}
	if (!here) {
		uint64_t asked = ring_head;
		unsigned held = wm_kosm_let_go();

		here = wait_answer(slot, id, serial, asked);
		wm_kosm_take_again(held);
		if (!here)
			return false;
	}
	if (val_out)
		*val_out = slot->value;
	if (status_out)
		*status_out = slot->status;
	return true;
}

bool wm_kosm_wait_queue(uint64_t commit_no, uint32_t timeout_ms)
{
	for (unsigned i = 0; i < 200; i++) {
		if (wm_kosm_completed() >= commit_no)
			return true;
		if (wm_kosm_has_error(NULL, 0))
			return false;
		YieldProcessor();
	}
	return sleep_for(KOSM_WAIT_QUEUE, commit_no, timeout_ms) && wm_kosm_completed() >= commit_no;
}

// Until the commit is done, however long that takes. False: it never will be,
// and what it writes must not be read or used again. Nobody does when the
// process ends.
bool wm_kosm_wait_commit(uint64_t commit_no)
{
	while (!wm_kosm_wait_queue(commit_no, 500)) {
		if (wm_kosm_gpu_lost() || wm_process_ending())
			return false;
		Sleep(1);
	}
	return true;
}

uint64_t wm_kosm_read_event(uint32_t slot)
{
	if (!events || slot >= events_count)
		return 0;
	return __atomic_load_n(&events[slot], __ATOMIC_ACQUIRE);
}

bool wm_kosm_wait_event(uint32_t slot, uint64_t value, uint64_t timeout_ms)
{
	struct ruxnwddm_escape_kosm_wait w;
	LONG st = 0;

	if (!events || slot >= events_count)
		return false;
	if (wm_kosm_read_event(slot) >= value)
		return true;
	if (!timeout_ms)
		return false;
	for (unsigned i = 0; i < 100; i++) {
		if (wm_kosm_read_event(slot) >= value)
			return true;
		YieldProcessor();
	}
	memset(&w, 0, sizeof(w));
	w.what = KOSM_WAIT_EVENT;
	w.index = slot;
	w.value = value;
	w.timeout_ns = timeout_ms == ~0ULL
		? (LONGLONG)((uint64_t)wm_kosm_timeout_ms() * 1000000ULL)
		: (LONGLONG)(timeout_ms * 1000000ULL);
	pvg_kmt_kosm_escape(RUXNWDDM_ESCAPE_KOSM_WAIT, &w, sizeof(w), &st);
	return wm_kosm_read_event(slot) >= value;
}

bool wm_kosm_bind_event(uint32_t slot, uint64_t value, HANDLE win32_event)
{
	struct ruxnwddm_escape_kosm_event_bind b;
	LONG st = 0;

	if (!events || slot >= events_count || !win32_event)
		return false;
	memset(&b, 0, sizeof(b));
	b.what = KOSM_WAIT_EVENT;
	b.index = slot;
	b.value = value;
	b.event_handle = (ULONG_PTR)win32_event;
	return pvg_kmt_kosm_escape(RUXNWDDM_ESCAPE_KOSM_EVENT_BIND, &b, sizeof(b), &st);
}

static bool wait_region_ready(uint32_t reg_id, uint32_t serial, uint64_t size,
			      const struct kosm_region_slot **slot_out)
{
	const struct kosm_region_slot *slot;
	struct wm_reply reply = {0};

	if (!hdr || !reg_id || reg_id >= hdr->regions_count)
		return false;
	slot = (const struct kosm_region_slot *)((const uint8_t *)hdr + hdr->regions_offset) + reg_id;
	*slot_out = slot;
	for (unsigned i = 0; i < 400; i++) {
		if (__atomic_load_n(&slot->serial, __ATOMIC_ACQUIRE) == serial)
			return true;
		if (!ring_usable())
			return false;
		YieldProcessor();
	}
	while (__atomic_load_n(&slot->serial, __ATOMIC_ACQUIRE) != serial) {
		uint64_t seq = __atomic_load_n(&hdr->values_seq, __ATOMIC_ACQUIRE);

		if (__atomic_load_n(&slot->serial, __ATOMIC_ACQUIRE) == serial)
			break;
		if (wm_kosm_gpu_lost())
			return false;
		// The request went through the kernel's ring. The helper sleeps
		// only when that is read, and then a small region is there. A
		// large one it still maps, or it is busy, maybe for another program.
		bool due = size <= REGION_AT_ONCE && __atomic_load_n(&dp->helper_sleeping, __ATOMIC_ACQUIRE);

		if (wm_reply_late(&reply, GetTickCount64(), due, wm_kosm_timeout_ms())) {
			if (reply.busy_ms >= WM_HELPER_LIMIT_MS)
				__atomic_store_n(&gpu_lost, 1, __ATOMIC_RELEASE);
			pvg_log("FAILED: kosm wait_region_ready reg=%u: no answer, the Mac idle for %llu ms and busy for %llu ms",
				reg_id, (unsigned long long)reply.due_ms, (unsigned long long)reply.busy_ms);
			return false;
		}
		if (!sleep_for(KOSM_WAIT_VALUE, seq, 1000))
			return false;
	}
	return true;
}

// Asks the kernel for a region and waits for the Mac to have it, with the lock
// let go for the wait. The region is given back when that fails.
static bool region_new(struct ruxnwddm_escape_kosm_region *reg, const char *what, uint64_t *gpu_base)
{
	const struct kosm_region_slot *slot = NULL;
	struct ruxnwddm_escape_kosm_region_free rf;
	LONG st = 0;

	if (!pvg_kmt_kosm_escape(RUXNWDDM_ESCAPE_KOSM_REGION, reg, sizeof(*reg), &st)) {
		pvg_log("FAILED: kosm region %s (%llu bytes, handle=%lu token=%016llx): status 0x%08lx", what,
			(unsigned long long)reg->size, (unsigned long)reg->surface_handle,
			(unsigned long long)reg->surface_token, (unsigned long)st);
		return false;
	}
	uint64_t size = reg->kind == KOSM_REGION_GUEST ? reg->size : 0;
	unsigned held = wm_kosm_let_go();
	bool ok = wait_region_ready(reg->region, reg->serial, size, &slot);

	wm_kosm_take_again(held);
	if (ok && slot->status == KOSM_ERR_NONE) {
		*gpu_base = slot->gpu_base;
		return true;
	}
	pvg_log("FAILED: kosm region %u (%s) host status %u", reg->region, what, ok ? slot->status : 999u);
	memset(&rf, 0, sizeof(rf));
	rf.region = reg->region;
	rf.serial = reg->serial;
	pvg_kmt_kosm_escape(RUXNWDDM_ESCAPE_KOSM_REGION_FREE, &rf, sizeof(rf), NULL);
	return false;
}

bool wm_kosm_region_alloc_guest(uint64_t size, bool wc, bool streams,
				uint32_t *region_out, uint32_t *serial_out,
				uint64_t *gpu_base_out, void **va_out)
{
	struct ruxnwddm_escape_kosm_region reg;
	uint64_t gpu_base = 0;

	if (connected)
		wm_kosm_reap();	// first take back what is free by now
	memset(&reg, 0, sizeof(reg));
	reg.size = align_up_u64(size ? size : KOSM_HOST_PAGE, KOSM_HOST_PAGE);
	reg.kind = KOSM_REGION_GUEST;
	reg.flags = (wc ? KOSM_REGION_WRITE_COMBINED : 0u) |
		    (streams ? KOSM_REGION_STREAMS : 0u);
	if (!region_new(&reg, "guest", &gpu_base))
		return false;
	if (region_out)
		*region_out = reg.region;
	if (serial_out)
		*serial_out = reg.serial;
	if (gpu_base_out)
		*gpu_base_out = gpu_base;
	if (va_out)
		*va_out = (void *)(uintptr_t)reg.user_va;
	return true;
}

static bool region_open_surface(bool imported, ULONG surface_handle, ULONG64 token,
				uint32_t pixel_format, uint32_t *region_out,
				uint32_t *serial_out, uint32_t *w_out,
				uint32_t *h_out, uint32_t *pitch_out)
{
	struct ruxnwddm_escape_kosm_region reg;
	uint32_t rflags = 0, rhandle = 0;
	uint64_t rtoken = 0, gpu_base = 0;

	memset(&reg, 0, sizeof(reg));
	reg.kind = KOSM_REGION_SURFACE;
	reg.surface_format = pixel_format;
	wm_kosm_fill_surface_region_flags(imported, (uint32_t)surface_handle, (uint64_t)token,
					  &rflags, &rhandle, &rtoken);
	reg.flags = rflags;
	reg.surface_handle = rhandle;
	reg.surface_token = rtoken;
	if (!region_new(&reg, imported ? "surface import" : "surface own", &gpu_base))
		return false;
	*region_out = reg.region;
	*serial_out = reg.serial;
	*w_out = reg.width;
	*h_out = reg.height;
	*pitch_out = reg.pitch;
	return true;
}

bool wm_kosm_region_own_surface(ULONG surface_handle, uint32_t pixel_format,
				uint32_t *region_out, uint32_t *serial_out,
				uint32_t *w_out, uint32_t *h_out, uint32_t *pitch_out)
{
	return region_open_surface(false, surface_handle, 0, pixel_format,
				   region_out, serial_out, w_out, h_out, pitch_out);
}

bool wm_kosm_region_import_surface(ULONG64 token, uint32_t pixel_format,
				   uint32_t *region_out, uint32_t *serial_out,
				   uint32_t *w_out, uint32_t *h_out, uint32_t *pitch_out)
{
	return region_open_surface(true, 0, token, pixel_format,
				   region_out, serial_out, w_out, h_out, pitch_out);
}

void wm_kosm_destroy_id_now(uint32_t id)
{
	uint32_t rec[2] = { KOSM_HDR(KOSM_OP_DESTROY, 2, 1), id };

	wm_kosm_ring_write(rec, sizeof(rec));
	wm_kosm_free_id(id);
}

#include "wm_kosm_slabs.inc"

// Bytes for the record the caller writes next. wm_kosm_stage_written follows.
// Bytes in use stay so until the Mac has read them, which a pipeline build ahead
// of them in the ring holds back: the lock is let go for that.
bool wm_kosm_stage_blob(const void *bytes, uint32_t size, uint32_t *region_out, uint32_t *offset_out)
{
	if (!stage_region_id)
		return false;
	for (;;) {
		uint64_t until = 0;
		enum wm_stage_answer a = wm_stage_put(&stage, size, __atomic_load_n(&hdr->consumed, __ATOMIC_ACQUIRE),
						      offset_out, &until);

		if (a == WM_STAGE_PUT)
			break;
		if (a == WM_STAGE_NEVER)
			return false;
		wm_kosm_publish();
		unsigned held = wm_kosm_let_go();
		bool go_on = !wm_kosm_gpu_lost() && sleep_for(KOSM_WAIT_CONSUMED, until, 1000);

		wm_kosm_take_again(held);
		if (!go_on)
			return false;
	}
	memcpy(stage_va + *offset_out, bytes, size);
	*region_out = stage_region_id;
	return true;
}

void wm_kosm_stage_written(bool written)
{
	wm_stage_written(&stage, written ? ring_head : 0);
}

static bool create_arg_table(uint32_t *id_out)
{
	uint32_t id = wm_kosm_alloc_id(false);
	struct kosm_create_argument_table rec = {0};

	if (!id)
		return false;
	rec.hdr = KOSM_HDR(KOSM_OP_CREATE_ARGUMENT_TABLE,
			   KOSM_WORDS(struct kosm_create_argument_table), KOSM_ARG_MAX_TEXTURES);
	rec.id = id;
	rec.max_buffers = KOSM_ARG_MAX_BUFFERS;
	if (!wm_kosm_ring_write(&rec, sizeof(rec)))
		return false;
	*id_out = id;
	return true;
}

bool wm_kosm_try_open(void)
{
	struct ruxnwddm_escape_kosm_open esc;

	if (connected)
		return true;
	if (!wm_open_context(&esc))
		return false;
	wm_open_log_line("KOSM_OPEN ok ctx=%u version=0x%x values=%u block=%u ring=%u",
		      esc.ctx_index, esc.version, esc.values_count, esc.block_size, esc.ring_size);
	if (esc.version < ((KOSM_VERSION_MAJOR << 16) | 4u) || !esc.block_va || !esc.device_va) {
		wm_open_log_line("KOSM_OPEN unusable ctx=%u block_mapped=%d device_mapped=%d",
			      esc.ctx_index, !!esc.block_va, !!esc.device_va);
		return false;
	}
	hdr = (struct kosm_ctx_header *)(uintptr_t)esc.block_va;
	dp = (const struct kosm_device_page *)(uintptr_t)esc.device_va;
	doorbell = esc.doorbell_va ? (volatile uint32_t *)(uintptr_t)esc.doorbell_va : NULL;
	ring = (uint8_t *)hdr + hdr->ring_offset;
	ring_size = hdr->ring_size; ring_mask = ring_size - 1u;
	values = (struct kosm_value_slot *)((uint8_t *)hdr + hdr->values_offset);
	events = (volatile uint64_t *)((uint8_t *)hdr + hdr->events_offset);
	values_count = hdr->values_count; events_count = hdr->events_count;
	wm_kosm_ids_init(values_count);

	if (!create_arg_table(&vs_table_id) || !create_arg_table(&fs_table_id) ||
	    !create_arg_table(&cs_table_id)) {
		pvg_log("FAILED: kosm ctx %u initial argument tables", esc.ctx_index);
		return false;
	}
	if (!wm_kosm_region_alloc_guest(STAGE_BYTES, false, false, &stage_region_id,
					&stage_region_serial, NULL, (void **)&stage_va)) {
		pvg_log("FAILED: kosm ctx %u initial staging", esc.ctx_index);
		return false;
	}
	kosm_version = esc.version;
	kosm_ctx_index = esc.ctx_index;
	kosm_open_serial = esc.open_serial;
	if (kosm_version >= ((KOSM_VERSION_MAJOR << 16) | 10u)) {
		if ((dp->caps.features & KOSM_FEATURE_MESH) &&
		    (!create_arg_table(&os_table_id) || !create_arg_table(&ms_table_id))) {
			pvg_log("FAILED: kosm ctx %u object/mesh arg table setup", esc.ctx_index);
			return false;
		}
		if (dp->caps.features & KOSM_FEATURE_TIMESTAMPS) {
			uint32_t fid = wm_kosm_alloc_id(false);
			struct kosm_create_sync sr = {0};
			sr.hdr = KOSM_HDR(KOSM_OP_CREATE_SYNC, KOSM_WORDS(sr), KOSM_SYNC_FENCE);
			sr.id = fid;
			if (fid && wm_kosm_ring_write(&sr, sizeof(sr)))
				resolve_fence_id = fid;
			else if (fid)
				wm_kosm_free_id(fid);
		}
	}
	wm_kosm_publish();
	connected = true;
	pvg_log("kosm: connected protocol %u.%u, ctx %u, device '%s', doorbell %s",
		esc.version >> 16, esc.version & 0xffffu, esc.ctx_index,
		dp->caps.name, doorbell ? "bar4" : "escape");
	return true;
}
