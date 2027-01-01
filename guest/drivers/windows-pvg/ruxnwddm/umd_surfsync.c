// SPDX-License-Identifier: MIT
//
// Cross-process per-surface reader-writer lock backed by Local\RuxnSurfSync
// (umd_surfsync.h). Opt out with RUXNUMD_SURFSYNC=0 for A/B diagnostics.

#include "umd.h"
#include "umd_surfsync.h"
#include <sddl.h>
#include <stddef.h>

// Kosmodrom 1.12 feature bits matching kosm_protocol.h.
#define KOSM_FEATURE_SHOW_WAIT		(1u << 20)
#define KOSM_FEATURE_QUEUE_WAIT_CTX	(1u << 21)

#define SURFSYNC_MAGIC		0x53465352u	// "RSFS"
#define SURFSYNC_VERSION	2u
#define SURFSYNC_SLOTS		128u
#define SURFSYNC_READ_MASK	0x0000FFFFL
#define SURFSYNC_WRITE_MASK	0x7FFF0000L
#define SURFSYNC_WRITE_ONE	0x00010000L
#define SURFSYNC_RECLAIM_MS	2000u

typedef int (*KOSM_GET_IDENTITY)(unsigned int *ctx, unsigned int *serial,
				 unsigned int *epoch, unsigned int *features);
typedef unsigned long long (*KOSM_LAST_COMMIT)(void);
typedef int (*KOSM_QUEUE_WAIT_CTX)(unsigned int ctx, unsigned int queue,
				   unsigned int open_serial, unsigned long long commit_no);
typedef int (*KOSM_MARK_SURFACE_COMMIT)(unsigned long long token, unsigned long long commit_no);
typedef void (WINAPI *KOSM_SURFACE_COMMIT_FN)(unsigned long long token, int is_write,
					      unsigned int ctx, unsigned int serial,
					      unsigned int epoch, unsigned int features,
					      unsigned long long commit_no);
typedef void (*KOSM_SET_SURFACE_COMMIT_NOTIFY)(KOSM_SURFACE_COMMIT_FN fn);

struct surfsync_slot {
	volatile LONG64 token;		//  0: surface_token (0 = unused)
	volatile LONG state;		//  8: CPU fallback: bits 0..15 readers, bits 16..30 writers
	volatile LONG read_pid;		// 12: last reader PID
	volatile LONG write_pid;	// 16: last writer PID
	volatile ULONG read_ms;		// 20: GetTickCount() of last read_begin
	volatile ULONG write_ms;	// 24: GetTickCount() of last write_begin
	volatile ULONG last_ms;		// 28: GetTickCount() of last release
	volatile LONG gpu_pending;	// 32: GPU pending-commit gate (same mask layout as state)
	ULONG reserved[7];		// 36..63: cache-line pad
	// Cache line 2: seqlocked Kosmodrom 1.12 GPU-to-GPU commit tuples.
	volatile LONG gpu_seq;		// 64: odd while updating writer/reader tuple
	ULONG write_ctx;		// 68: last writer Kosmodrom ctx_index
	ULONG write_serial;		// 72: last writer open_serial
	ULONG write_epoch;		// 76: last writer helper_epoch
	ULONG64 write_commit;		// 80: last writer commit_no
	ULONG read_ctx;			// 88: last reader Kosmodrom ctx_index
	ULONG read_serial;		// 92: last reader open_serial
	ULONG read_epoch;		// 96: last reader helper_epoch
	ULONG gpu_pad0;			// 100
	ULONG64 read_commit;		// 104: last reader commit_no
	volatile LONG gpu_owner_pid;	// 112: PID holding odd gpu_seq (dead-owner recovery)
	ULONG write_queue;		// 116: last writer Kosmodrom queue index (0 for DXMT)
	ULONG read_queue;		// 120: last reader Kosmodrom queue index (0 for DXMT)
	ULONG gpu_reserved[1];		// 124..127
};

struct surfsync_table {
	volatile ULONG magic;		//  0
	ULONG version;			//  4
	volatile LONG read_begins;	//  8
	volatile LONG read_waits;	// 12
	volatile LONG write_begins;	// 16
	volatile LONG write_waits;	// 20
	volatile LONG timeouts;		// 24
	volatile LONG stale_clears;	// 28
	volatile LONG gpu_read_waits;	// 32: KOSM_OP_QUEUE_WAIT_CTX waits by readers
	volatile LONG gpu_write_waits;	// 36: KOSM_OP_QUEUE_WAIT_CTX waits by writers
	volatile LONG gpu_show_marks;	// 40: KOSM_SHOW_WAIT_COMMIT stamps
	ULONG reserved[5];		// 44..63
	struct surfsync_slot slots[SURFSYNC_SLOTS];
};

_Static_assert(sizeof(struct surfsync_slot) == 128, "surfsync_slot size");
_Static_assert(offsetof(struct surfsync_slot, gpu_pending) == 32, "surfsync_slot gpu_pending offset");
_Static_assert(offsetof(struct surfsync_slot, write_queue) == 116, "surfsync_slot write_queue offset");
_Static_assert(offsetof(struct surfsync_slot, read_queue) == 120, "surfsync_slot read_queue offset");
_Static_assert(offsetof(struct surfsync_table, slots) == 64, "surfsync_table layout");

static INIT_ONCE sync_once = INIT_ONCE_STATIC_INIT;
static struct surfsync_table *sync_table;
static LONG sync_ready;
static LONG64 sync_spin_ticks;		// ~1 ms of Yield/SwitchToThread
static LONG64 sync_timeout_ticks;	// ~62 ms bounded wait
static LONG sync_my_pid;
static LONG sync_gpu_disabled;
typedef void (*FLUSH_FAULTS)(BOOL all);
static FLUSH_FAULTS flush_winemetal;
typedef void (*ARM_PRESENT)(HANDLE, const struct lens_present *);
static ARM_PRESENT arm_winemetal;
static KOSM_GET_IDENTITY kosm_get_identity;
static KOSM_LAST_COMMIT kosm_last_commit;
static KOSM_QUEUE_WAIT_CTX kosm_queue_wait_ctx;
static KOSM_MARK_SURFACE_COMMIT kosm_mark_surface_commit;
static KOSM_SET_SURFACE_COMMIT_NOTIFY kosm_set_surface_commit_notify;
// Per-process counts of active CPU s->state and GPU s->gpu_pending holds per
// slot. When wm_kosm_cb_commit() releases a GPU pending hold early, it adds a
// credit to local_gpu_*_committed so the later _end call at GPU completion is
// a clean no-op without touching a pipelined next frame's pending hold.
static volatile LONG local_cpu_reads[SURFSYNC_SLOTS];
static volatile LONG local_cpu_writes[SURFSYNC_SLOTS];
static volatile LONG local_gpu_reads[SURFSYNC_SLOTS];
static volatile LONG local_gpu_writes[SURFSYNC_SLOTS];
static volatile LONG local_gpu_read_committed[SURFSYNC_SLOTS];
static volatile LONG local_gpu_write_committed[SURFSYNC_SLOTS];

struct surfsync_wait_cache {
	ULONG64 token;
	ULONG my_ctx, my_serial, my_epoch;
	ULONG ctx, queue, serial, epoch;
	ULONG64 commit;
};

struct surfsync_show_cache {
	ULONG64 token;
	ULONG serial, epoch;
	ULONG64 commit;
};

static SRWLOCK local_cache_lock = SRWLOCK_INIT;
static struct surfsync_wait_cache local_last_read_wait[SURFSYNC_SLOTS];
static struct surfsync_wait_cache local_last_write_wait[SURFSYNC_SLOTS];
static struct surfsync_show_cache local_last_show_mark[SURFSYNC_SLOTS];

static inline LONG surfsync_load32(volatile LONG *p)
{
	return __atomic_load_n(p, __ATOMIC_ACQUIRE);
}

static inline ULONG64 surfsync_load64(volatile LONG64 *p)
{
#if defined(_WIN64)
	return (ULONG64)__atomic_load_n(p, __ATOMIC_ACQUIRE);
#else
	return (ULONG64)InterlockedCompareExchange64(p, 0, 0);
#endif
}

static void WINAPI surfsync_on_kosm_commit(unsigned long long token, int is_write,
					   unsigned int ctx, unsigned int serial,
					   unsigned int epoch, unsigned int features,
					   unsigned long long commit_no);

static BOOL process_dead(LONG pid);
static LONG64 qpc_now(void);

static BOOL try_dec_local(volatile LONG *count)
{
	for (;;) {
		LONG cur = surfsync_load32(count);

		if (cur <= 0)
			return FALSE;
		if (InterlockedCompareExchange(count, cur - 1, cur) == cur)
			return TRUE;
	}
}

static HANDLE open_or_create_section(const WCHAR *name, BOOL *created)
{
	// Allow Everyone and AppContainer (UWP/Edge) full access, and set a Low
	// Mandatory Integrity Label so Medium/Low-IL apps can map a section
	// created by High/System-IL dwm.exe.
	static const WCHAR sddl[] = L"D:(A;;GA;;;WD)(A;;GA;;;AC)S:(ML;;NW;;;LW)";
	PSECURITY_DESCRIPTOR sd = NULL;
	SECURITY_ATTRIBUTES sa;
	HANDLE h = NULL;
	DWORD err = 0;

	*created = FALSE;
	if (ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl, SDDL_REVISION_1, &sd, NULL)) {
		sa.nLength = sizeof(sa);
		sa.lpSecurityDescriptor = sd;
		sa.bInheritHandle = FALSE;
		h = CreateFileMappingW(INVALID_HANDLE_VALUE, &sa, PAGE_READWRITE, 0,
				       (DWORD)sizeof(struct surfsync_table), name);
		err = GetLastError();
		LocalFree(sd);
	}
	if (!h) {
		h = OpenFileMappingW(FILE_MAP_ALL_ACCESS, FALSE, name);
		err = h ? ERROR_ALREADY_EXISTS : GetLastError();
	}
	if (!h) {
		SECURITY_DESCRIPTOR fallback;

		if (InitializeSecurityDescriptor(&fallback, SECURITY_DESCRIPTOR_REVISION) &&
		    SetSecurityDescriptorDacl(&fallback, TRUE, NULL, FALSE)) {
			sa.nLength = sizeof(sa);
			sa.lpSecurityDescriptor = &fallback;
			sa.bInheritHandle = FALSE;
			h = CreateFileMappingW(INVALID_HANDLE_VALUE, &sa, PAGE_READWRITE, 0,
					       (DWORD)sizeof(struct surfsync_table), name);
			err = GetLastError();
		}
	}
	if (!h) {
		umd_logf("umd surfsync: section open/create failed err=%u pid=%u",
			 (ULONG64)err, (ULONG64)GetCurrentProcessId());
		return NULL;
	}
	*created = (err != ERROR_ALREADY_EXISTS);
	return h;
}

static BOOL CALLBACK init_table(INIT_ONCE *once, void *arg, void **context)
{
	char env[4];
	LARGE_INTEGER freq;
	HANDLE section;
	struct surfsync_table *t;
	BOOL created = FALSE;

	UNREFERENCED_PARAMETER(once);
	UNREFERENCED_PARAMETER(arg);
	UNREFERENCED_PARAMETER(context);
	if (GetEnvironmentVariableA("RUXNUMD_SURFSYNC", env, sizeof(env)) == 1 && env[0] == '0') {
		__atomic_store_n(&sync_ready, 1, __ATOMIC_RELEASE);
		return TRUE;
	}
	if (GetEnvironmentVariableA("RUXNUMD_GPU_SURFSYNC", env, sizeof(env)) == 1 && env[0] == '0')
		__atomic_store_n(&sync_gpu_disabled, 1, __ATOMIC_RELEASE);
	sync_my_pid = (LONG)GetCurrentProcessId();
	QueryPerformanceFrequency(&freq);
	// Bit shifts keep 32-bit x86 free of 64-bit CRT division helpers.
	sync_spin_ticks = freq.QuadPart >> 10;		// ~0.98 ms
	sync_timeout_ticks = freq.QuadPart >> 4;	// ~62.5 ms
	if (sync_spin_ticks < 1)
		sync_spin_ticks = 1;
	if (sync_timeout_ticks < 1)
		sync_timeout_ticks = 1;

	section = open_or_create_section(L"Local\\RuxnSurfSync2", &created);
	if (!section) {
		__atomic_store_n(&sync_ready, 1, __ATOMIC_RELEASE);
		return TRUE;
	}
	t = (struct surfsync_table *)MapViewOfFile(section, FILE_MAP_ALL_ACCESS, 0, 0,
						   sizeof(struct surfsync_table));
	if (!t) {
		umd_logf("umd surfsync: MapViewOfFile failed err=%u pid=%u",
			 (ULONG64)GetLastError(), (ULONG64)(ULONG)sync_my_pid);
		CloseHandle(section);
		__atomic_store_n(&sync_ready, 1, __ATOMIC_RELEASE);
		return TRUE;
	}
	// Keep the section handle open for the lifetime of the process so the
	// named object stays alive while any process maps it.
	if (__atomic_load_n(&t->magic, __ATOMIC_ACQUIRE) != SURFSYNC_MAGIC) {
		t->version = SURFSYNC_VERSION;
		__atomic_store_n(&t->magic, SURFSYNC_MAGIC, __ATOMIC_RELEASE);
	}
	sync_table = t;
	umd_logf("umd surfsync: active pid=%u created=%u reads=%u writes=%u rwait=%u wwait=%u",
		 (ULONG64)(ULONG)sync_my_pid, (ULONG64)created,
		 (ULONG64)(ULONG)t->read_begins, (ULONG64)(ULONG)t->write_begins,
		 (ULONG64)(ULONG)t->read_waits, (ULONG64)(ULONG)t->write_waits);
	__atomic_store_n(&sync_ready, 1, __ATOMIC_RELEASE);
	return TRUE;
}

void umd_surfsync_bind_winemetal(HMODULE winemetal)
{
	if (!winemetal)
		return;
	__atomic_store_n(&flush_winemetal, (FLUSH_FAULTS)(void *)GetProcAddress(winemetal, "RuxnLensFlush"),
			 __ATOMIC_RELEASE);
	__atomic_store_n(&arm_winemetal, (ARM_PRESENT)(void *)GetProcAddress(winemetal, "RuxnLensArm"), __ATOMIC_RELEASE);
	kosm_get_identity = (KOSM_GET_IDENTITY)(void *)GetProcAddress(winemetal, "RuxnKosmGetContextIdentity");
	kosm_last_commit = (KOSM_LAST_COMMIT)(void *)GetProcAddress(winemetal, "RuxnKosmLastCommit");
	kosm_queue_wait_ctx = (KOSM_QUEUE_WAIT_CTX)(void *)GetProcAddress(winemetal, "RuxnKosmQueueWaitCtx");
	kosm_mark_surface_commit = (KOSM_MARK_SURFACE_COMMIT)(void *)GetProcAddress(winemetal, "RuxnKosmMarkSurfaceCommit");
	kosm_set_surface_commit_notify =
		(KOSM_SET_SURFACE_COMMIT_NOTIFY)(void *)GetProcAddress(winemetal, "RuxnKosmSetSurfaceCommitNotify");
	if (kosm_set_surface_commit_notify)
		kosm_set_surface_commit_notify(surfsync_on_kosm_commit);
}

void umd_arm_present(HANDLE handle, const struct lens_present *p)
{
	ARM_PRESENT arm = __atomic_load_n(&arm_winemetal, __ATOMIC_ACQUIRE);
	if (arm)
		arm(handle, p);
}

// Each library owns its own registration and counts. Both inner device
// loaders retain the winemetal module for the lifetime of the process.
void umd_flush_faults(BOOL all)
{
	FLUSH_FAULTS flush = __atomic_load_n(&flush_winemetal, __ATOMIC_ACQUIRE);
	lens_flush_faults(all);
	if (flush)
		flush(all);
}

static BOOL gpu_sync_identity(unsigned int *ctx, unsigned int *serial,
			      unsigned int *epoch, unsigned int *features)
{
	if (__atomic_load_n(&sync_gpu_disabled, __ATOMIC_ACQUIRE))
		return FALSE;
	if (!kosm_get_identity || !kosm_last_commit || !kosm_queue_wait_ctx)
		return FALSE;
	if (!kosm_get_identity(ctx, serial, epoch, features))
		return FALSE;
	return (*features & KOSM_FEATURE_QUEUE_WAIT_CTX) != 0 && *serial != 0;
}

static struct surfsync_table *table_get(void);

BOOL umd_surfsync_gpu_enabled(void)
{
	unsigned int ctx = 0, serial = 0, epoch = 0, features = 0;

	return table_get() != NULL && gpu_sync_identity(&ctx, &serial, &epoch, &features);
}

static BOOL slot_gpu_try_lock(struct surfsync_table *t, struct surfsync_slot *s)
{
	LONG64 start = 0;
	UINT spins = 0;

	for (;;) {
		LONG cur = __atomic_load_n(&s->gpu_seq, __ATOMIC_ACQUIRE);

		if ((cur & 1) == 0) {
			if (InterlockedCompareExchange(&s->gpu_seq, cur + 1, cur) == cur) {
				__atomic_store_n(&s->gpu_owner_pid, sync_my_pid, __ATOMIC_RELEASE);
				return TRUE;
			}
			continue;
		}
		if (spins == 0)
			start = qpc_now();
		if (spins < 64) {
			spins++;
			YieldProcessor();
			continue;
		}
		if (qpc_now() - start < sync_spin_ticks) {
			SwitchToThread();
			continue;
		}
		// Bounded cross-process lock: recover only if the holder died;
		// otherwise bail out cleanly so a preempted peer never wedges us.
		if (process_dead(__atomic_load_n(&s->gpu_owner_pid, __ATOMIC_ACQUIRE))) {
			if (InterlockedCompareExchange(&s->gpu_seq, cur + 2, cur) == cur) {
				__atomic_store_n(&s->gpu_owner_pid, sync_my_pid, __ATOMIC_RELEASE);
				if (t)
					InterlockedIncrement(&t->stale_clears);
				return TRUE;
			}
			continue;
		}
		return FALSE;
	}
}

static void slot_gpu_unlock(struct surfsync_slot *s)
{
	__atomic_store_n(&s->gpu_owner_pid, 0, __ATOMIC_RELEASE);
	__atomic_fetch_add(&s->gpu_seq, 1, __ATOMIC_RELEASE);
}

static BOOL slot_read_tuple(struct surfsync_slot *s, BOOL writer,
			    ULONG *ctx, ULONG *queue, ULONG *serial, ULONG *epoch, ULONG64 *commit)
{
	for (UINT tries = 0; tries < 8; tries++) {
		LONG seq1 = __atomic_load_n(&s->gpu_seq, __ATOMIC_ACQUIRE);

		if (seq1 & 1) {
			YieldProcessor();
			continue;
		}
		if (writer) {
			*ctx = s->write_ctx;
			*queue = s->write_queue;
			*serial = s->write_serial;
			*epoch = s->write_epoch;
			*commit = s->write_commit;
		} else {
			*ctx = s->read_ctx;
			*queue = s->read_queue;
			*serial = s->read_serial;
			*epoch = s->read_epoch;
			*commit = s->read_commit;
		}
		__atomic_thread_fence(__ATOMIC_ACQUIRE);
		if (__atomic_load_n(&s->gpu_seq, __ATOMIC_RELAXED) == seq1)
			return *commit != 0 && *serial != 0;
	}
	return FALSE;
}

static void slot_clear_gpu(struct surfsync_table *t, struct surfsync_slot *s)
{
	InterlockedExchange(&s->gpu_pending, 0);
	if (!slot_gpu_try_lock(t, s))
		return;
	s->write_ctx = s->write_serial = s->write_epoch = s->write_queue = 0;
	s->write_commit = 0;
	s->read_ctx = s->read_serial = s->read_epoch = s->read_queue = 0;
	s->read_commit = 0;
	slot_gpu_unlock(s);
}

static struct surfsync_table *table_get(void)
{
	if (!__atomic_load_n(&sync_ready, __ATOMIC_ACQUIRE))
		InitOnceExecuteOnce(&sync_once, init_table, NULL, NULL);
	return sync_table;
}

static UINT hash_token(ULONG64 token)
{
	return (UINT)((token ^ (token >> 16) ^ (token >> 32)) & (SURFSYNC_SLOTS - 1));
}

static struct surfsync_slot *find_slot(struct surfsync_table *t, ULONG64 token, BOOL create)
{
	UINT start = hash_token(token), i;
	DWORD now;

	for (i = 0; i < SURFSYNC_SLOTS; i++) {
		struct surfsync_slot *s = &t->slots[(start + i) & (SURFSYNC_SLOTS - 1)];

		if (surfsync_load64(&s->token) == token)
			return s;
	}
	if (!create)
		return NULL;
	now = GetTickCount();
	for (i = 0; i < SURFSYNC_SLOTS; i++) {
		struct surfsync_slot *s = &t->slots[(start + i) & (SURFSYNC_SLOTS - 1)];
		ULONG64 cur = surfsync_load64(&s->token);

		if (cur == token)
			return s;
		if (cur == 0) {
			if (InterlockedCompareExchange64(&s->token, (LONG64)token, 0) == 0) {
				slot_clear_gpu(t, s);
				s->last_ms = now ? now : 1;
				return s;
			}
			if (surfsync_load64(&s->token) == token)
				return s;
		} else if (surfsync_load32(&s->state) == 0 &&
			   surfsync_load32(&s->gpu_pending) == 0 &&
			   s->last_ms != 0 && (DWORD)(now - s->last_ms) >= SURFSYNC_RECLAIM_MS) {
			if (InterlockedCompareExchange64(&s->token, (LONG64)token, (LONG64)cur) == (LONG64)cur) {
				slot_clear_gpu(t, s);
				s->last_ms = now ? now : 1;
				return s;
			}
		}
	}
	return NULL;
}

// Returns TRUE only when the process is known to have exited. ACCESS_DENIED
// (e.g. a Medium-IL game probing High-IL dwm.exe) means the process is alive.
static BOOL process_dead(LONG pid)
{
	HANDLE h;
	DWORD code = 0;
	BOOL dead = FALSE;

	if (pid <= 0)
		return TRUE;
	h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, (DWORD)pid);
	if (!h)
		return GetLastError() == ERROR_INVALID_PARAMETER;
	if (GetExitCodeProcess(h, &code) && code != STILL_ACTIVE)
		dead = TRUE;
	CloseHandle(h);
	return dead;
}

static LONG64 qpc_now(void)
{
	LARGE_INTEGER q;

	QueryPerformanceCounter(&q);
	return q.QuadPart;
}

static void wait_pause(LONG64 elapsed)
{
	if (elapsed < sync_spin_ticks)
		SwitchToThread();
	else
		Sleep(1);
}

static void dec_field_readers(volatile LONG *field, struct surfsync_slot *s)
{
	for (;;) {
		LONG cur = surfsync_load32(field);

		if ((cur & SURFSYNC_READ_MASK) == 0)
			return;
		if (InterlockedCompareExchange(field, cur - 1, cur) == cur) {
			DWORD now = GetTickCount();

			s->last_ms = now ? now : 1;
			return;
		}
	}
}

static void dec_field_writers(volatile LONG *field, struct surfsync_slot *s)
{
	for (;;) {
		LONG cur = surfsync_load32(field);

		if ((cur & SURFSYNC_WRITE_MASK) == 0)
			return;
		if (InterlockedCompareExchange(field, cur - SURFSYNC_WRITE_ONE, cur) == cur) {
			DWORD now = GetTickCount();

			s->last_ms = now ? now : 1;
			return;
		}
	}
}

static void dec_readers(struct surfsync_slot *s) { dec_field_readers(&s->state, s); }
static void dec_writers(struct surfsync_slot *s) { dec_field_writers(&s->state, s); }
static void dec_pending_readers(struct surfsync_slot *s) { dec_field_readers(&s->gpu_pending, s); }
static void dec_pending_writers(struct surfsync_slot *s) { dec_field_writers(&s->gpu_pending, s); }

static BOOL queue_wait_ctx_dedup(UINT idx, BOOL is_write, ULONG64 token,
				 ULONG my_ctx, ULONG my_serial, ULONG my_epoch,
				 ULONG ctx, ULONG queue, ULONG serial, ULONG epoch, ULONG64 cno)
{
	struct surfsync_wait_cache *c = is_write ? &local_last_write_wait[idx] : &local_last_read_wait[idx];
	BOOL ok;

	AcquireSRWLockExclusive(&local_cache_lock);
	if (c->token == token &&
	    c->my_ctx == my_ctx && c->my_serial == my_serial && c->my_epoch == my_epoch &&
	    c->ctx == ctx && c->queue == queue && c->serial == serial && c->epoch == epoch &&
	    cno <= c->commit) {
		ReleaseSRWLockExclusive(&local_cache_lock);
		return FALSE;
	}
	ok = kosm_queue_wait_ctx(ctx, queue, serial, cno) != 0;
	if (ok) {
		c->token = token;
		c->my_ctx = my_ctx;
		c->my_serial = my_serial;
		c->my_epoch = my_epoch;
		c->ctx = ctx;
		c->queue = queue;
		c->serial = serial;
		c->epoch = epoch;
		c->commit = cno;
	}
	ReleaseSRWLockExclusive(&local_cache_lock);
	return ok;
}

static BOOL mark_surface_commit_dedup(UINT idx, ULONG64 token, ULONG serial, ULONG epoch,
				      ULONG64 cno, BOOL slot_unchanged)
{
	struct surfsync_show_cache *c = &local_last_show_mark[idx];
	BOOL skip = FALSE;

	if (!kosm_mark_surface_commit)
		return FALSE;
	if (slot_unchanged) {
		AcquireSRWLockShared(&local_cache_lock);
		skip = (c->token == token && c->serial == serial && c->epoch == epoch &&
			cno <= c->commit);
		ReleaseSRWLockShared(&local_cache_lock);
		if (skip)
			return FALSE;
	}
	if (!kosm_mark_surface_commit(token, cno))
		return FALSE;
	AcquireSRWLockExclusive(&local_cache_lock);
	if (c->token != token || c->serial != serial || c->epoch != epoch || cno > c->commit) {
		c->token = token;
		c->serial = serial;
		c->epoch = epoch;
		c->commit = cno;
	}
	ReleaseSRWLockExclusive(&local_cache_lock);
	return TRUE;
}

static BOOL publish_tuple(struct surfsync_table *t, struct surfsync_slot *s, BOOL is_write,
			  ULONG ctx, ULONG queue, ULONG serial, ULONG epoch, ULONG64 cno)
{
	ULONG ectx = 0, equeue = 0, eserial = 0, eepoch = 0;
	ULONG64 ecno = 0;
	DWORD now;

	if (slot_read_tuple(s, is_write, &ectx, &equeue, &eserial, &eepoch, &ecno) &&
	    ectx == ctx && equeue == queue && eserial == serial && eepoch == epoch && cno <= ecno) {
		now = GetTickCount();
		s->last_ms = now ? now : 1;
		return TRUE;
	}
	if (slot_gpu_try_lock(t, s)) {
		if (is_write) {
			s->write_ctx = ctx;
			s->write_queue = queue;
			s->write_serial = serial;
			s->write_epoch = epoch;
			s->write_commit = cno;
		} else {
			s->read_ctx = ctx;
			s->read_queue = queue;
			s->read_serial = serial;
			s->read_epoch = epoch;
			s->read_commit = cno;
		}
		slot_gpu_unlock(s);
		now = GetTickCount();
		s->last_ms = now ? now : 1;
	}
	return FALSE;
}

static void WINAPI surfsync_on_kosm_commit(unsigned long long token, int is_write,
					   unsigned int ctx, unsigned int serial,
					   unsigned int epoch, unsigned int features,
					   unsigned long long commit_no)
{
	struct surfsync_table *t;
	struct surfsync_slot *s;
	BOOL slot_unchanged;
	UINT idx;

	if (is_write && lens_enabled(LENS_DEEP))
		lens_writer(token, ctx, serial, commit_no);
	if (!token || !commit_no || !serial || __atomic_load_n(&sync_gpu_disabled, __ATOMIC_ACQUIRE))
		return;
	if (!(features & KOSM_FEATURE_QUEUE_WAIT_CTX))
		return;
	t = table_get();
	if (!t)
		return;
	s = find_slot(t, token, TRUE);
	if (!s)
		return;
	idx = (UINT)(s - t->slots);
	// Winemetal has committed a buffer which names this surface for reading.
	// Take the writer before releasing any pending read hold. It may have
	// changed since encoding. write_pid names the last write_begin, so only
	// the tuple protected by gpu_seq can identify the published write.
	if (!is_write && lens_enabled(LENS_DEEP)) {
		ULONG wctx, wqueue, wserial, wepoch;
		ULONG64 wcno;

		if (surfsync_load64(&s->token) == token &&
		    slot_read_tuple(s, TRUE, &wctx, &wqueue, &wserial, &wepoch, &wcno) &&
		    wepoch == epoch && surfsync_load64(&s->token) == token)
			lens_read(wctx, wserial, wqueue, wcno, ctx, serial, commit_no);
	}
	slot_unchanged = publish_tuple(t, s, is_write != 0, ctx, 0, serial, epoch, commit_no);
	if (is_write && (features & KOSM_FEATURE_SHOW_WAIT) &&
	    mark_surface_commit_dedup(idx, token, serial, epoch, commit_no, slot_unchanged))
		InterlockedIncrement(&t->gpu_show_marks);
	if (is_write) {
		if (try_dec_local(&local_gpu_writes[idx])) {
			dec_pending_writers(s);
			InterlockedIncrement(&local_gpu_write_committed[idx]);
		}
	} else {
		if (try_dec_local(&local_gpu_reads[idx])) {
			dec_pending_readers(s);
			InterlockedIncrement(&local_gpu_read_committed[idx]);
		}
	}
}

void umd_surfsync_publish_read(ULONG64 token)
{
	struct surfsync_table *t;
	struct surfsync_slot *s;
	unsigned int ctx = 0, serial = 0, epoch = 0, features = 0;
	unsigned long long cno;

	if (!token || !gpu_sync_identity(&ctx, &serial, &epoch, &features))
		return;
	cno = kosm_last_commit();
	if (!cno)
		return;
	t = table_get();
	if (!t)
		return;
	s = find_slot(t, token, TRUE);
	if (!s)
		return;
	(void)publish_tuple(t, s, FALSE, ctx, 0, serial, epoch, cno);
}

void umd_surfsync_publish_write(ULONG64 token)
{
	struct surfsync_table *t;
	struct surfsync_slot *s = NULL;
	BOOL slot_unchanged = FALSE;
	unsigned int ctx = 0, serial = 0, epoch = 0, features = 0;
	unsigned long long cno;

	if (!token || !gpu_sync_identity(&ctx, &serial, &epoch, &features))
		return;
	cno = kosm_last_commit();
	if (!cno)
		return;
	t = table_get();
	if (t) {
		s = find_slot(t, token, TRUE);
		if (s)
			slot_unchanged = publish_tuple(t, s, TRUE, ctx, 0, serial, epoch, cno);
	}
	if ((features & KOSM_FEATURE_SHOW_WAIT) &&
	    (s ? mark_surface_commit_dedup((UINT)(s - t->slots), token, serial, epoch, cno, slot_unchanged)
	       : (kosm_mark_surface_commit && kosm_mark_surface_commit(token, cno))) && t)
		InterlockedIncrement(&t->gpu_show_marks);
}

// Acquire a reader/writer hold on `field` (either s->gpu_pending or s->state),
// waiting boundedly for opposite-direction holds from other PIDs to drain.
// Returns FALSE only if the slot's token changed concurrently (caller retries).
static BOOL acquire_rw_field(struct surfsync_table *t, struct surfsync_slot *s,
			     volatile LONG *field, volatile LONG *local_count,
			     ULONG64 token, BOOL is_write, BOOL *waited_io)
{
	LONG64 start = 0;
	UINT spins = 0;
	LONG peer_mask = is_write ? SURFSYNC_READ_MASK : SURFSYNC_WRITE_MASK;
	LONG self_mask = is_write ? SURFSYNC_WRITE_MASK : SURFSYNC_READ_MASK;
	LONG self_one = is_write ? SURFSYNC_WRITE_ONE : 1;

	for (;;) {
		LONG cur = surfsync_load32(field);
		LONG peers = cur & peer_mask;
		LONG selfs = cur & self_mask;
		LONG peer_pid = is_write ? s->read_pid : s->write_pid;

		if (peers == 0 || peer_pid == sync_my_pid) {
			LONG next = selfs < self_mask ? cur + self_one : cur;

			if (InterlockedCompareExchange(field, next, cur) == cur) {
				if (surfsync_load64(&s->token) != token) {
					if (next != cur) {
						if (is_write)
							dec_field_writers(field, s);
						else
							dec_field_readers(field, s);
					}
					return FALSE;
				}
				if (next != cur)
					InterlockedIncrement(local_count);
				if (is_write) {
					s->write_pid = sync_my_pid;
					s->write_ms = GetTickCount();
				} else {
					s->read_pid = sync_my_pid;
					s->read_ms = GetTickCount();
				}
				return TRUE;
			}
			continue;
		}
		if (!*waited_io) {
			*waited_io = TRUE;
			start = qpc_now();
			InterlockedIncrement(is_write ? &t->write_waits : &t->read_waits);
		}
		if (spins < 64) {
			spins++;
			YieldProcessor();
			continue;
		}
		{
			LONG64 elapsed = qpc_now() - start;

			if (elapsed >= sync_timeout_ticks) {
				if (process_dead(peer_pid)) {
					LONG cleared = cur & ~peer_mask;

					if (InterlockedCompareExchange(field, cleared, cur) == cur) {
						InterlockedIncrement(&t->stale_clears);
						continue;
					}
				}
				{
					LONG next = selfs < self_mask ? cur + self_one : cur;

					if (InterlockedCompareExchange(field, next, cur) == cur) {
						if (next != cur)
							InterlockedIncrement(local_count);
						InterlockedIncrement(&t->timeouts);
						if (is_write) {
							s->write_pid = sync_my_pid;
							s->write_ms = GetTickCount();
						} else {
							s->read_pid = sync_my_pid;
							s->read_ms = GetTickCount();
						}
						return TRUE;
					}
				}
				continue;
			}
			wait_pause(elapsed);
		}
	}
}

void umd_surfsync_read_begin(ULONG64 token)
{
	struct surfsync_table *t;
	struct surfsync_slot *s;
	unsigned int my_ctx = 0, my_serial = 0, my_epoch = 0, features = 0;
	BOOL waited = FALSE;

	if (!token)
		return;
	t = table_get();
	if (!t)
		return;
retry_slot:
	s = find_slot(t, token, TRUE);
	if (!s)
		return;
	if (!waited)
		InterlockedIncrement(&t->read_begins);
	if (gpu_sync_identity(&my_ctx, &my_serial, &my_epoch, &features)) {
		UINT idx = (UINT)(s - t->slots);
		ULONG wctx = 0, wqueue = 0, wser = 0, wepoch = 0;
		ULONG64 wcno = 0;

		// Wait only for any in-flight writer CPU encode to commit (not GPU
		// completion), then queue a GPU-to-GPU wait on the true commit_no.
		if (!acquire_rw_field(t, s, &s->gpu_pending, &local_gpu_reads[idx],
				      token, FALSE, &waited))
			goto retry_slot;
		if (slot_read_tuple(s, TRUE, &wctx, &wqueue, &wser, &wepoch, &wcno) &&
		    wepoch == my_epoch && !(wctx == my_ctx && wser == my_serial && wqueue == 0)) {
			if (queue_wait_ctx_dedup(idx, FALSE, token, my_ctx, my_serial, my_epoch,
						 wctx, wqueue, wser, wepoch, wcno))
				InterlockedIncrement(&t->gpu_read_waits);
		}
		return;
	}
	if (!acquire_rw_field(t, s, &s->state, &local_cpu_reads[(UINT)(s - t->slots)],
			      token, FALSE, &waited))
		goto retry_slot;
}

void umd_surfsync_read_end(ULONG64 token)
{
	struct surfsync_table *t;
	struct surfsync_slot *s;
	UINT idx;

	if (!token)
		return;
	t = table_get();
	if (!t)
		return;
	s = find_slot(t, token, FALSE);
	if (!s)
		return;
	idx = (UINT)(s - t->slots);
	if (try_dec_local(&local_cpu_reads[idx])) {
		dec_readers(s);
		return;
	}
	if (try_dec_local(&local_gpu_read_committed[idx]))
		return;
	if (try_dec_local(&local_gpu_reads[idx]))
		dec_pending_readers(s);
}

void umd_surfsync_write_begin(ULONG64 token)
{
	struct surfsync_table *t;
	struct surfsync_slot *s;
	unsigned int my_ctx = 0, my_serial = 0, my_epoch = 0, features = 0;
	BOOL waited = FALSE;

	if (!token)
		return;
	t = table_get();
	if (!t)
		return;
retry_slot:
	s = find_slot(t, token, TRUE);
	if (!s)
		return;
	if (!waited)
		InterlockedIncrement(&t->write_begins);
	if (gpu_sync_identity(&my_ctx, &my_serial, &my_epoch, &features)) {
		UINT idx = (UINT)(s - t->slots);
		ULONG rctx = 0, rqueue = 0, rser = 0, repoch = 0;
		ULONG64 rcno = 0;

		if (!acquire_rw_field(t, s, &s->gpu_pending, &local_gpu_writes[idx],
				      token, TRUE, &waited))
			goto retry_slot;
		if (slot_read_tuple(s, FALSE, &rctx, &rqueue, &rser, &repoch, &rcno) &&
		    repoch == my_epoch && !(rctx == my_ctx && rser == my_serial && rqueue == 0)) {
			if (queue_wait_ctx_dedup(idx, TRUE, token, my_ctx, my_serial, my_epoch,
						 rctx, rqueue, rser, repoch, rcno))
				InterlockedIncrement(&t->gpu_write_waits);
		}
		return;
	}
	if (!acquire_rw_field(t, s, &s->state, &local_cpu_writes[(UINT)(s - t->slots)],
			      token, TRUE, &waited))
		goto retry_slot;
}

BOOL umd_surfsync_write_rearm(ULONG64 token)
{
	struct surfsync_table *t;
	struct surfsync_slot *s;
	unsigned int my_ctx = 0, my_serial = 0, my_epoch = 0, features = 0;
	UINT idx;

	if (!token || !gpu_sync_identity(&my_ctx, &my_serial, &my_epoch, &features))
		return FALSE;
	t = table_get();
	if (!t)
		return FALSE;
	s = find_slot(t, token, TRUE);
	if (!s)
		return FALSE;
	idx = (UINT)(s - t->slots);
	for (;;) {
		LONG cur = surfsync_load32(&s->gpu_pending);
		LONG writers = cur & SURFSYNC_WRITE_MASK;
		LONG next = writers < SURFSYNC_WRITE_MASK ? cur + SURFSYNC_WRITE_ONE : cur;

		if (InterlockedCompareExchange(&s->gpu_pending, next, cur) == cur) {
			if (surfsync_load64(&s->token) != token) {
				if (next != cur)
					dec_pending_writers(s);
				return FALSE;
			}
			if (next != cur) {
				InterlockedIncrement(&local_gpu_writes[idx]);
				s->write_pid = sync_my_pid;
				s->write_ms = GetTickCount();
				return TRUE;
			}
			return FALSE;
		}
	}
}

void umd_surfsync_write_end(ULONG64 token)
{
	struct surfsync_table *t;
	struct surfsync_slot *s;
	UINT idx;

	if (!token)
		return;
	t = table_get();
	if (!t)
		return;
	s = find_slot(t, token, FALSE);
	if (!s)
		return;
	idx = (UINT)(s - t->slots);
	if (try_dec_local(&local_cpu_writes[idx])) {
		dec_writers(s);
		return;
	}
	if (try_dec_local(&local_gpu_write_committed[idx]))
		return;
	if (try_dec_local(&local_gpu_writes[idx]))
		dec_pending_writers(s);
}

void umd_surfsync_log_stats(const char *who)
{
	struct surfsync_table *t = sync_table;

	if (!t)
		return;
	umd_logf("umd surfsync %s: reads=%u rwait=%u gpu_rwait=%u writes=%u wwait=%u gpu_wwait=%u show_marks=%u timeouts=%u stale=%u",
		 UMD_S(who ? who : ""), (ULONG64)(ULONG)t->read_begins, (ULONG64)(ULONG)t->read_waits,
		 (ULONG64)(ULONG)t->gpu_read_waits, (ULONG64)(ULONG)t->write_begins,
		 (ULONG64)(ULONG)t->write_waits, (ULONG64)(ULONG)t->gpu_write_waits,
		 (ULONG64)(ULONG)t->gpu_show_marks, (ULONG64)(ULONG)t->timeouts,
		 (ULONG64)(ULONG)t->stale_clears);
}
