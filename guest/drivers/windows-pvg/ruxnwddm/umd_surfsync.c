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

struct surfsync_slot {
	volatile LONG64 token;		//  0: surface_token (0 = unused)
	volatile LONG state;		//  8: bits 0..15 readers, bits 16..30 writers
	volatile LONG read_pid;		// 12: last reader PID
	volatile LONG write_pid;	// 16: last writer PID
	volatile ULONG read_ms;		// 20: GetTickCount() of last read_begin
	volatile ULONG write_ms;	// 24: GetTickCount() of last write_begin
	volatile ULONG last_ms;		// 28: GetTickCount() of last release
	ULONG reserved[8];		// 32..63: cache-line pad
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
	ULONG gpu_reserved[3];		// 116..127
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
_Static_assert(offsetof(struct surfsync_table, slots) == 64, "surfsync_table layout");

static INIT_ONCE sync_once = INIT_ONCE_STATIC_INIT;
static struct surfsync_table *sync_table;
static LONG sync_ready;
static LONG64 sync_spin_ticks;		// ~1 ms of Yield/SwitchToThread
static LONG64 sync_timeout_ticks;	// ~62 ms bounded wait
static LONG sync_my_pid;
static LONG sync_gpu_disabled;
static KOSM_GET_IDENTITY kosm_get_identity;
static KOSM_LAST_COMMIT kosm_last_commit;
static KOSM_QUEUE_WAIT_CTX kosm_queue_wait_ctx;
static KOSM_MARK_SURFACE_COMMIT kosm_mark_surface_commit;
// Per-process counts of active CPU s->state holds per slot, so _end only
// decrements s->state when this process actually acquired it (not on GPU fast-path).
static volatile LONG local_cpu_reads[SURFSYNC_SLOTS];
static volatile LONG local_cpu_writes[SURFSYNC_SLOTS];

static BOOL process_dead(LONG pid);
static LONG64 qpc_now(void);

static BOOL try_dec_local(volatile LONG *count)
{
	for (;;) {
		LONG cur = InterlockedCompareExchange(count, 0, 0);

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
	kosm_get_identity = (KOSM_GET_IDENTITY)(void *)GetProcAddress(winemetal, "RuxnKosmGetContextIdentity");
	kosm_last_commit = (KOSM_LAST_COMMIT)(void *)GetProcAddress(winemetal, "RuxnKosmLastCommit");
	kosm_queue_wait_ctx = (KOSM_QUEUE_WAIT_CTX)(void *)GetProcAddress(winemetal, "RuxnKosmQueueWaitCtx");
	kosm_mark_surface_commit = (KOSM_MARK_SURFACE_COMMIT)(void *)GetProcAddress(winemetal, "RuxnKosmMarkSurfaceCommit");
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
			    ULONG *ctx, ULONG *serial, ULONG *epoch, ULONG64 *commit)
{
	for (UINT tries = 0; tries < 8; tries++) {
		LONG seq1 = __atomic_load_n(&s->gpu_seq, __ATOMIC_ACQUIRE);

		if (seq1 & 1) {
			YieldProcessor();
			continue;
		}
		if (writer) {
			*ctx = s->write_ctx;
			*serial = s->write_serial;
			*epoch = s->write_epoch;
			*commit = s->write_commit;
		} else {
			*ctx = s->read_ctx;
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
	if (!slot_gpu_try_lock(t, s))
		return;
	s->write_ctx = s->write_serial = s->write_epoch = 0;
	s->write_commit = 0;
	s->read_ctx = s->read_serial = s->read_epoch = 0;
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

		if ((ULONG64)InterlockedCompareExchange64(&s->token, 0, 0) == token)
			return s;
	}
	if (!create)
		return NULL;
	now = GetTickCount();
	for (i = 0; i < SURFSYNC_SLOTS; i++) {
		struct surfsync_slot *s = &t->slots[(start + i) & (SURFSYNC_SLOTS - 1)];
		LONG64 cur = InterlockedCompareExchange64(&s->token, 0, 0);

		if (cur == (LONG64)token)
			return s;
		if (cur == 0) {
			if (InterlockedCompareExchange64(&s->token, (LONG64)token, 0) == 0) {
				slot_clear_gpu(t, s);
				s->last_ms = now ? now : 1;
				return s;
			}
			if ((ULONG64)InterlockedCompareExchange64(&s->token, 0, 0) == token)
				return s;
		} else if (InterlockedCompareExchange(&s->state, 0, 0) == 0 &&
			   s->last_ms != 0 && (DWORD)(now - s->last_ms) >= SURFSYNC_RECLAIM_MS) {
			if (InterlockedCompareExchange64(&s->token, (LONG64)token, cur) == cur) {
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

static void wait_pause(LONG64 start, UINT *spins)
{
	if (*spins < 64) {
		(*spins)++;
		YieldProcessor();
	} else if (qpc_now() - start < sync_spin_ticks) {
		SwitchToThread();
	} else {
		Sleep(1);
	}
}

static void dec_readers(struct surfsync_slot *s)
{
	for (;;) {
		LONG cur = InterlockedCompareExchange(&s->state, 0, 0);

		if ((cur & SURFSYNC_READ_MASK) == 0)
			return;
		if (InterlockedCompareExchange(&s->state, cur - 1, cur) == cur) {
			DWORD now = GetTickCount();

			s->last_ms = now ? now : 1;
			return;
		}
	}
}

static void dec_writers(struct surfsync_slot *s)
{
	for (;;) {
		LONG cur = InterlockedCompareExchange(&s->state, 0, 0);

		if ((cur & SURFSYNC_WRITE_MASK) == 0)
			return;
		if (InterlockedCompareExchange(&s->state, cur - SURFSYNC_WRITE_ONE, cur) == cur) {
			DWORD now = GetTickCount();

			s->last_ms = now ? now : 1;
			return;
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
	if (slot_gpu_try_lock(t, s)) {
		s->read_ctx = ctx;
		s->read_serial = serial;
		s->read_epoch = epoch;
		s->read_commit = cno;
		slot_gpu_unlock(s);
		s->last_ms = GetTickCount() ? GetTickCount() : 1;
	}
}

void umd_surfsync_publish_write(ULONG64 token)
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
	if (t) {
		s = find_slot(t, token, TRUE);
		if (s && slot_gpu_try_lock(t, s)) {
			s->write_ctx = ctx;
			s->write_serial = serial;
			s->write_epoch = epoch;
			s->write_commit = cno;
			slot_gpu_unlock(s);
			s->last_ms = GetTickCount() ? GetTickCount() : 1;
		}
	}
	if ((features & KOSM_FEATURE_SHOW_WAIT) && kosm_mark_surface_commit &&
	    kosm_mark_surface_commit(token, cno) && t)
		InterlockedIncrement(&t->gpu_show_marks);
}

void umd_surfsync_read_begin(ULONG64 token)
{
	struct surfsync_table *t;
	struct surfsync_slot *s;
	unsigned int my_ctx = 0, my_serial = 0, my_epoch = 0, features = 0;
	LONG64 start = 0;
	UINT spins = 0;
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
		ULONG wctx = 0, wser = 0, wepoch = 0;
		ULONG64 wcno = 0;

		if (slot_read_tuple(s, TRUE, &wctx, &wser, &wepoch, &wcno) && wepoch == my_epoch) {
			BOOL synced = (wctx == my_ctx && wser == my_serial);

			if (!synced && kosm_queue_wait_ctx(wctx, 0, wser, wcno)) {
				InterlockedIncrement(&t->gpu_read_waits);
				synced = TRUE;
			}
			if (synced) {
				s->read_pid = sync_my_pid;
				s->read_ms = GetTickCount();
				return;
			}
		}
	}
	for (;;) {
		LONG cur = InterlockedCompareExchange(&s->state, 0, 0);
		LONG writers = cur & SURFSYNC_WRITE_MASK;
		LONG readers = cur & SURFSYNC_READ_MASK;

		if (writers == 0 || s->write_pid == sync_my_pid) {
			LONG next = readers < SURFSYNC_READ_MASK ? cur + 1 : cur;

			if (InterlockedCompareExchange(&s->state, next, cur) == cur) {
				if ((ULONG64)InterlockedCompareExchange64(&s->token, 0, 0) != token) {
					if (next != cur)
						dec_readers(s);
					goto retry_slot;
				}
				if (next != cur)
					InterlockedIncrement(&local_cpu_reads[(UINT)(s - t->slots)]);
				s->read_pid = sync_my_pid;
				s->read_ms = GetTickCount();
				return;
			}
			continue;
		}
		if (!waited) {
			waited = TRUE;
			start = qpc_now();
			InterlockedIncrement(&t->read_waits);
		}
		if (qpc_now() - start >= sync_timeout_ticks) {
			LONG wpid = s->write_pid;

			if (process_dead(wpid)) {
				LONG cleared = cur & ~SURFSYNC_WRITE_MASK;

				if (InterlockedCompareExchange(&s->state, cleared, cur) == cur) {
					InterlockedIncrement(&t->stale_clears);
					continue;
				}
			}
			// Bounded wait: proceed without altering the live writer's bits.
			{
				LONG next = readers < SURFSYNC_READ_MASK ? cur + 1 : cur;

				if (InterlockedCompareExchange(&s->state, next, cur) == cur) {
					if (next != cur)
						InterlockedIncrement(&local_cpu_reads[(UINT)(s - t->slots)]);
					InterlockedIncrement(&t->timeouts);
					s->read_pid = sync_my_pid;
					s->read_ms = GetTickCount();
					return;
				}
			}
			continue;
		}
		wait_pause(start, &spins);
	}
}

void umd_surfsync_read_end(ULONG64 token)
{
	struct surfsync_table *t;
	struct surfsync_slot *s;

	if (!token)
		return;
	t = table_get();
	if (!t)
		return;
	s = find_slot(t, token, FALSE);
	if (!s)
		return;
	if (try_dec_local(&local_cpu_reads[(UINT)(s - t->slots)]))
		dec_readers(s);
}

void umd_surfsync_write_begin(ULONG64 token)
{
	struct surfsync_table *t;
	struct surfsync_slot *s;
	unsigned int my_ctx = 0, my_serial = 0, my_epoch = 0, features = 0;
	LONG64 start = 0;
	UINT spins = 0;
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
		ULONG rctx = 0, rser = 0, repoch = 0;
		ULONG64 rcno = 0;

		if (slot_read_tuple(s, FALSE, &rctx, &rser, &repoch, &rcno) && repoch == my_epoch) {
			BOOL synced = (rctx == my_ctx && rser == my_serial);

			if (!synced && kosm_queue_wait_ctx(rctx, 0, rser, rcno)) {
				InterlockedIncrement(&t->gpu_write_waits);
				synced = TRUE;
			}
			if (synced) {
				s->write_pid = sync_my_pid;
				s->write_ms = GetTickCount();
				return;
			}
		}
	}
	for (;;) {
		LONG cur = InterlockedCompareExchange(&s->state, 0, 0);
		LONG readers = cur & SURFSYNC_READ_MASK;
		LONG writers = cur & SURFSYNC_WRITE_MASK;

		if (readers == 0 || s->read_pid == sync_my_pid) {
			LONG next = writers < SURFSYNC_WRITE_MASK ? cur + SURFSYNC_WRITE_ONE : cur;

			if (InterlockedCompareExchange(&s->state, next, cur) == cur) {
				if ((ULONG64)InterlockedCompareExchange64(&s->token, 0, 0) != token) {
					if (next != cur)
						dec_writers(s);
					goto retry_slot;
				}
				if (next != cur)
					InterlockedIncrement(&local_cpu_writes[(UINT)(s - t->slots)]);
				s->write_pid = sync_my_pid;
				s->write_ms = GetTickCount();
				return;
			}
			continue;
		}
		if (!waited) {
			waited = TRUE;
			start = qpc_now();
			InterlockedIncrement(&t->write_waits);
		}
		if (qpc_now() - start >= sync_timeout_ticks) {
			LONG rpid = s->read_pid;

			if (process_dead(rpid)) {
				LONG cleared = cur & ~SURFSYNC_READ_MASK;

				if (InterlockedCompareExchange(&s->state, cleared, cur) == cur) {
					InterlockedIncrement(&t->stale_clears);
					continue;
				}
			}
			{
				LONG next = writers < SURFSYNC_WRITE_MASK ? cur + SURFSYNC_WRITE_ONE : cur;

				if (InterlockedCompareExchange(&s->state, next, cur) == cur) {
					if (next != cur)
						InterlockedIncrement(&local_cpu_writes[(UINT)(s - t->slots)]);
					InterlockedIncrement(&t->timeouts);
					s->write_pid = sync_my_pid;
					s->write_ms = GetTickCount();
					return;
				}
			}
			continue;
		}
		wait_pause(start, &spins);
	}
}

void umd_surfsync_write_end(ULONG64 token)
{
	struct surfsync_table *t;
	struct surfsync_slot *s;

	if (!token)
		return;
	t = table_get();
	if (!t)
		return;
	s = find_slot(t, token, FALSE);
	if (!s)
		return;
	if (try_dec_local(&local_cpu_writes[(UINT)(s - t->slots)]))
		dec_writers(s);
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
