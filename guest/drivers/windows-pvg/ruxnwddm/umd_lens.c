// SPDX-License-Identifier: MIT
//
// Guesthouse.Ruxnumd.Lens. llvm-mingw has evntprov.h but no
// TraceLoggingProvider.h. Use the same self-describing metadata on both
// toolchains. ETW takes the traits and schema out of the binary payload.
#ifndef WINVER
#define WINVER 0x0a00
#endif
#include "umd_lens.h"
#include <evntprov.h>

static const GUID provider_id =
	{0x1ffd689b, 0x213c, 0x5548, {0xcb, 0xd8, 0x67, 0x1c, 0x03, 0xda, 0x8e, 0x7f}};
static _Alignas(8) REGHANDLE registration;
static SRWLOCK emit_lock = SRWLOCK_INIT;
static BOOLEAN (NTAPI *shutting_down)(void);

static BOOL exiting(void)
{
	return shutting_down && shutting_down();
}

ULONG lens_keywords;

#pragma pack(push, 1)
#define TRAITS(name) struct { USHORT size; char data[sizeof(name)]; }
#define EVENT(schema) struct { USHORT size; char data[sizeof(schema)]; }
#define PROVIDER "Guesthouse.Ruxnumd.Lens"
static const TRAITS(PROVIDER) traits = {sizeof(traits), PROVIDER};
// No tags, then the event name and pairs of field name and TlgIn type.
// Detail is a nul-terminated string with TlgOutUTF8. Append new fields only.
#define FAULT_SCHEMA "\0Fault\0version\0\004kind\0\004count\0\010detail\0\202\043"
#define FRAME_SCHEMA "\0FrameCommit\0version\0\004frame\0\012ctx\0\006queue\0\006open_serial\0\010" \
	"commit_no\0\012present_tid\0\010present_qpc\0\012"
#define READ_SCHEMA "\0FrameRead\0version\0\004producer_ctx\0\006producer_open_serial\0\010" \
	"producer_queue\0\006producer_commit_no\0\012reader_ctx\0\006reader_open_serial\0\010" \
	"reader_queue\0\006reader_commit_no\0\012"
static const EVENT(FAULT_SCHEMA) fault_meta = {sizeof(fault_meta) - 1, FAULT_SCHEMA};
static const EVENT(FRAME_SCHEMA) frame_meta = {sizeof(frame_meta) - 1, FRAME_SCHEMA};
static const EVENT(READ_SCHEMA) read_meta = {sizeof(read_meta) - 1, READ_SCHEMA};

struct fault_data {
	UCHAR version, kind;
	ULONG count;
	char detail[121];
};

struct frame_data {
	UCHAR version;
	ULONG64 frame;
	USHORT ctx, queue;
	ULONG open_serial;
	ULONG64 commit_no;
	ULONG present_tid;
	ULONG64 present_qpc;
};

struct read_data {
	UCHAR version;
	struct {
		USHORT ctx;
		ULONG serial;
		USHORT queue;
		ULONG64 commit;
	} producer, reader;
};
#pragma pack(pop)
_Static_assert(sizeof(struct read_data) == 33, "Lens FrameRead layout");
_Static_assert(sizeof(struct frame_data) == 37, "Lens FrameCommit layout");
_Static_assert(FIELD_OFFSET(struct fault_data, detail) == 6, "Lens Fault layout");

static void write_locked(UCHAR opcode, ULONG keyword, const void *meta, ULONG size, const void *data, ULONG bytes)
{
	const EVENT_DESCRIPTOR event = {0, 0, 11, 4, opcode, 0, keyword};
	EVENT_DATA_DESCRIPTOR d[3];

	EventDataDescCreate(&d[0], &traits, sizeof(traits));
	d[0].Reserved = 2; // provider metadata
	EventDataDescCreate(&d[1], meta, size);
	d[1].Reserved = 1; // event metadata
	EventDataDescCreate(&d[2], data, bytes);
	REGHANDLE h = __atomic_load_n(&registration, __ATOMIC_ACQUIRE);
	if (h)
		EventWriteTransfer(h, &event, NULL, NULL, 3, d);
}

static void write_event(UCHAR opcode, ULONG keyword, const void *meta, ULONG size, const void *data, ULONG bytes)
{
	if (exiting())
		return;
	AcquireSRWLockShared(&emit_lock);
	write_locked(opcode, keyword, meta, size, data, bytes);
	ReleaseSRWLockShared(&emit_lock);
}

// A site is a static address in this DLL or DXMT, never the message's
// variable contents. A storm of slightly different messages costs one slot.
struct rate {
	const void *place;
	ULONG kind, bytes;
	ULONG64 last;
	struct fault_data pending;
};
// The last seven slots take overflow by kind so a flood of one kind
// cannot silence the first device loss, missing draw, etc.
#define RATE_SITES 512
static struct rate rates[RATE_SITES + LENS_DXMT_ERROR];
// Earliest time to check the table, or zero with no pending repeats.
static _Alignas(8) ULONG64 due_ms;
static SRWLOCK rate_lock = SRWLOCK_INIT;

// Last committed write to each surface in this process, even with display
// synchronization turned off. A later commit on some other queue or surface
// must never be substituted for it. DXMT uses Kosmodrom queue zero.
struct writer {
	ULONG64 token, commit, generation;
	ULONG ctx, serial;
};
static struct writer writers[128];
static ULONG64 generation;
// Only winemetal uses these. Each DXMT queue encodes its chunks in order.
// A Flush1 can bind the Win32 event before or after its chunk was encoded.
struct pending_frame {
	HANDLE handle;
	ULONG event;
	ULONG64 value;
	struct lens_present present;
};
static struct pending_frame pending_frames[64];
struct signal {
	ULONG event;
	ULONG64 value, generation;
};
#define SIGNAL_HISTORY 256
static struct signal signals[SIGNAL_HISTORY];
static unsigned signal_next;
static SRWLOCK writer_lock = SRWLOCK_INIT;
static LONG64 frames;

static void NTAPI enabled(LPCGUID source, ULONG control, UCHAR level, ULONGLONG any, ULONGLONG all,
			  PEVENT_FILTER_DESCRIPTOR filter, void *context)
{
	ULONG bits = 0;
	(void)source; (void)filter; (void)context;
	if (exiting())
		return;
	if (control > 1)
		return; // a request for the current state
	if (control && (!level || level >= 4)) {
		for (ULONG k = LENS_LIGHT; k <= LENS_DEEP; k <<= 1)
			if ((!any || (any & k)) && (all & k) == all)
				bits |= k;
	}
	__atomic_store_n(&lens_keywords, bits, __ATOMIC_RELAXED);
	if (!(bits & LENS_DEEP)) {
		// The same process may be traced again after its surfaces have
		// changed hands. Never join a new frame to a previous run.
		AcquireSRWLockExclusive(&writer_lock);
		for (unsigned i = 0; i < ARRAYSIZE(writers); ++i)
			writers[i].token = 0;
		for (unsigned i = 0; i < ARRAYSIZE(pending_frames); ++i)
			pending_frames[i].handle = NULL;
		for (unsigned i = 0; i < ARRAYSIZE(signals); ++i)
			signals[i].event = 0;
		ReleaseSRWLockExclusive(&writer_lock);
	}
	if (!(bits & LENS_LIGHT)) {
		AcquireSRWLockExclusive(&rate_lock);
		for (unsigned i = 0; i < ARRAYSIZE(rates); ++i)
			rates[i].place = NULL;
		__atomic_store_n(&due_ms, 0, __ATOMIC_RELAXED);
		ReleaseSRWLockExclusive(&rate_lock);
	}
}

void lens_register(void)
{
	REGHANDLE h = 0;
#ifdef _WIN32
	shutting_down = (BOOLEAN (NTAPI *)(void))(void *)GetProcAddress(GetModuleHandleW(L"ntdll.dll"),
								       "RtlDllShutdownInProgress");
#endif
	if (!EventRegister(&provider_id, enabled, NULL, &h)) {
		__atomic_store_n(&registration, h, __ATOMIC_RELEASE);
		if (EventSetInformation(h, (EVENT_INFO_CLASS)2, (void *)&traits, sizeof(traits)))
			lens_unregister(FALSE);
	}
}

static void flush_locked(BOOL all);

void lens_unregister(BOOL process_exit)
{
	// At process exit the owner of any of these locks may have been killed.
	__atomic_store_n(&lens_keywords, 0, __ATOMIC_RELAXED);
	if (process_exit)
		return;
	// Wait for any repeats already taken out of the table but not yet
	// written. No other writer can slip between this scan and the swap.
	AcquireSRWLockExclusive(&emit_lock);
	flush_locked(TRUE);
	REGHANDLE h = __atomic_exchange_n(&registration, 0, __ATOMIC_ACQ_REL);
	ReleaseSRWLockExclusive(&emit_lock);
	if (h)
		EventUnregister(h);
	// A last enable callback may have raced the first store.
	__atomic_store_n(&lens_keywords, 0, __ATOMIC_RELAXED);
}

static ULONG fault_payload(struct fault_data *data, unsigned kind, const char *detail, ULONG count)
{
	ULONG i;
	data->version = 1;
	data->kind = (UCHAR)kind;
	data->count = count;
	for (i = 0; i < 120 && detail[i]; ++i)
		data->detail[i] = detail[i];
	if (i == 120 && (detail[i] & 0xc0) == 0x80) {
		ULONG start = i - 1;
		while (start && (detail[start] & 0xc0) == 0x80)
			--start;
		UCHAR lead = (UCHAR)detail[start];
		unsigned width = lead < 0xc2 || lead > 0xf4 ? 1 : lead < 0xe0 ? 2 : lead < 0xf0 ? 3 : 4;
		if (start + width > i)
			i = start;
	}
	data->detail[i] = 0;
	return 6 + i + 1;
}

// Under rate_lock. A slot can only have one outstanding deadline.
static void schedule(ULONG64 when)
{
	ULONG64 due = __atomic_load_n(&due_ms, __ATOMIC_RELAXED);
	if (!due || when < due)
		__atomic_store_n(&due_ms, when, __ATOMIC_RELAXED);
}

static void fault_locked(unsigned kind, const void *place, const char *detail)
{
	struct fault_data data;
	ULONG start = (ULONG)(((ULONG_PTR)place >> 3) ^ (kind * 131u));
	AcquireSRWLockExclusive(&rate_lock);
	ULONG64 now = GetTickCount64();
	struct rate *r = &rates[RATE_SITES + kind - 1];
	for (unsigned i = 0; i < RATE_SITES; ++i) {
		struct rate *slot = &rates[(start + i) % RATE_SITES];
		if (!slot->place || (slot->place == place && slot->kind == kind)) {
			r = slot;
			break;
		}
	}
	ULONG count = r->place ? r->pending.count : 0;
	if (r->place && now - r->last < 1000) {
		if (!count) {
			// A temporary diagnostic won't be valid at the next Present.
			r->bytes = fault_payload(&r->pending, kind, detail, 1);
			schedule(r->last + 1000);
		} else if (count != 0xffffffffu) {
			++r->pending.count;
		}
		ReleaseSRWLockExclusive(&rate_lock);
		return;
	}
	r->place = place;
	r->kind = kind;
	r->last = now;
	r->pending.count = 0;
	ReleaseSRWLockExclusive(&rate_lock);
	ULONG bytes = fault_payload(&data, kind, detail, count == 0xffffffffu ? count : count + 1);
	write_locked(10, LENS_LIGHT, &fault_meta, sizeof(fault_meta) - 1, &data, bytes);
}

void lens_fault(unsigned kind, const void *place, const char *detail)
{
	if (!place || !detail || !kind || kind > LENS_DXMT_ERROR || exiting())
		return;
	AcquireSRWLockShared(&emit_lock);
	if (lens_enabled(LENS_LIGHT))
		fault_locked(kind, place, detail);
	ReleaseSRWLockShared(&emit_lock);
}

// due_ms can be zero while a Present is partway through its scan. Only
// Present uses the hint. The final scan always waits for outstanding writes.
void lens_flush_faults(BOOL all)
{
	ULONG64 due = __atomic_load_n(&due_ms, __ATOMIC_RELAXED);
	if ((!all && !due) || exiting())
		return;
	if (all) {
		AcquireSRWLockExclusive(&emit_lock);
		flush_locked(TRUE);
		ReleaseSRWLockExclusive(&emit_lock);
	} else if (GetTickCount64() >= due) {
		AcquireSRWLockShared(&emit_lock);
		flush_locked(FALSE);
		ReleaseSRWLockShared(&emit_lock);
	}
}

static void flush_locked(BOOL all)
{
	AcquireSRWLockExclusive(&rate_lock);
	__atomic_store_n(&due_ms, 0, __ATOMIC_RELAXED);
	for (unsigned i = 0; i < ARRAYSIZE(rates); ++i) {
		struct rate *r = &rates[i];
		if (!r->place || !r->pending.count)
			continue;
		ULONG64 now = GetTickCount64();
		if (!all && now - r->last < 1000) {
			schedule(r->last + 1000);
			continue;
		}
		struct fault_data data = r->pending;
		ULONG bytes = r->bytes;
		r->last = now;
		r->pending.count = 0;
		ReleaseSRWLockExclusive(&rate_lock);
		write_locked(10, LENS_LIGHT, &fault_meta, sizeof(fault_meta) - 1, &data, bytes);
		AcquireSRWLockExclusive(&rate_lock);
	}
	ReleaseSRWLockExclusive(&rate_lock);
}

void lens_writer(ULONG64 token, ULONG ctx, ULONG serial, ULONG64 commit)
{
	unsigned slot = 0;
	if (!token || !serial || !commit || ctx > 0xffffu || exiting())
		return;
	AcquireSRWLockExclusive(&writer_lock);
	for (unsigned i = 0; i < ARRAYSIZE(writers); i++) {
		if (writers[i].token == token || !writers[i].token) {
			slot = i;
			break;
		}
		if (writers[i].commit < writers[slot].commit)
			slot = i;
	}
	struct writer *w = &writers[slot];
	if (lens_enabled(LENS_DEEP) && (w->token != token || w->ctx != ctx || w->serial != serial || w->commit < commit))
		*w = (struct writer){token, commit, ++generation, ctx, serial};
	ReleaseSRWLockExclusive(&writer_lock);
}

void lens_begin(struct lens_present *p, ULONG64 token)
{
	LARGE_INTEGER qpc;

	p->frame = (ULONG64)InterlockedIncrement64(&frames);
	p->token = token;
	p->tid = GetCurrentThreadId();
	QueryPerformanceCounter(&qpc);
	p->qpc = qpc.QuadPart;
}

static struct frame_data frame_locked(const struct lens_present *p, ULONG64 through)
{
	struct frame_data data = {1, p->frame, 0, 0, 0, 0, p->tid, p->qpc};

	for (unsigned i = 0; i < ARRAYSIZE(writers); ++i) {
		const struct writer *w = &writers[i];
		if (p->token && w->token == p->token && w->generation <= through) {
			data.ctx = (USHORT)w->ctx;
			data.open_serial = w->serial;
			data.commit_no = w->commit;
			break;
		}
	}
	return data;
}

static void emit_frame(const struct frame_data *data)
{
	write_event(11, LENS_DEEP, &frame_meta, sizeof(frame_meta) - 1, data, sizeof(*data));
}

void lens_present(const struct lens_present *p)
{
	if (exiting())
		return;
	AcquireSRWLockShared(&writer_lock);
	struct frame_data data = frame_locked(p, generation);
	ReleaseSRWLockShared(&writer_lock);
	emit_frame(&data);
}

void lens_arm(HANDLE handle, const struct lens_present *p)
{
	struct pending_frame *slot = NULL;

	if (exiting())
		return;
	AcquireSRWLockExclusive(&writer_lock);
	for (unsigned i = 0; i < ARRAYSIZE(pending_frames); ++i) {
		struct pending_frame *f = &pending_frames[i];
		if (f->handle == handle) {
			slot = f;
			break;
		}
		if (!f->handle)
			slot = f;
	}
	if (slot && (!p || lens_enabled(LENS_DEEP))) {
		if (p)
			*slot = (struct pending_frame){handle, 0, 0, *p};
		else
			slot->handle = NULL;
	}
	ReleaseSRWLockExclusive(&writer_lock);
}

// Keep the full event id and the writer generation at each signal. A
// bind may arrive several chunks later. A jump counts only when we saw
// the previous, lower value. An evicted crossing or an overwritten image
// is an unknown dependency, never evidence for a newer frame.
static BOOL reached_locked(const struct pending_frame *f, struct frame_data *data)
{
	const struct signal *crossing = NULL;
	for (unsigned n = 1; n <= SIGNAL_HISTORY; ++n) {
		const struct signal *s = &signals[(signal_next - n) % SIGNAL_HISTORY];
		if (s->event != f->event)
			continue;
		if (s->value < f->value) {
			if (!crossing)
				return FALSE;
			*data = frame_locked(&f->present, crossing->generation);
			return TRUE;
		}
		crossing = s;
	}
	if (crossing && crossing->value == f->value)
		*data = frame_locked(&f->present, crossing->generation);
	return crossing != NULL;
}

// With a handle, Flush1 is binding its event under the immediate context
// lock. Otherwise this is the encoder, after publishing the chunk's writes
// and before it can encode the next chunk.
void lens_sync(HANDLE handle, ULONG id, ULONG64 value)
{
	if (!id || exiting())
		return;
	AcquireSRWLockExclusive(&writer_lock);
	if (!lens_enabled(LENS_DEEP)) {
		ReleaseSRWLockExclusive(&writer_lock);
		return;
	}
	if (!handle) {
		if (!value) // a new event reused the id
			for (unsigned i = 0; i < SIGNAL_HISTORY; ++i)
				if (signals[i].event == id)
					signals[i].event = 0;
		signals[signal_next++ % SIGNAL_HISTORY] = (struct signal){id, value, generation};
	}
	for (unsigned i = 0; i < ARRAYSIZE(pending_frames); ++i) {
		struct pending_frame *f = &pending_frames[i];
		if (!f->handle)
			continue;
		if (handle) {
			if (f->handle != handle)
				continue;
			f->event = id;
			f->value = value;
		} else if (f->event != id) {
			continue;
		}
		struct frame_data data = {0};
		if (value && !reached_locked(f, &data))
			continue;
		f->handle = NULL;
		if (!data.commit_no)
			continue;
		ReleaseSRWLockExclusive(&writer_lock);
		emit_frame(&data);
		if (handle)
			return;
		AcquireSRWLockExclusive(&writer_lock);
	}
	ReleaseSRWLockExclusive(&writer_lock);
}

// The reader's PID is in the ETW header. DXMT has one context per process
// and submits to queue zero. A context index can be reused after a close.
void lens_read(ULONG writer_ctx, ULONG writer_serial, ULONG writer_queue, ULONG64 writer_commit,
	       ULONG reader_ctx, ULONG reader_serial, ULONG64 reader_commit)
{
	if (writer_ctx > 0xffffu || reader_ctx > 0xffffu || writer_queue > 0xffffu ||
	    !writer_serial || !reader_serial || !writer_commit || !reader_commit ||
	    (writer_ctx == reader_ctx && writer_serial == reader_serial))
		return;
	const struct read_data data = {
		1, {(USHORT)writer_ctx, writer_serial, (USHORT)writer_queue, writer_commit},
		{(USHORT)reader_ctx, reader_serial, 0, reader_commit},
	};
	write_event(12, LENS_DEEP, &read_meta, sizeof(read_meta) - 1, &data, sizeof(data));
}
