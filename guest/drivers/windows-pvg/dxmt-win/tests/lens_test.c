// SPDX-License-Identifier: MIT
#include <assert.h>
#include <stddef.h>
#include <stdio.h>
#include <windows.h>

#define NTAPI
#define ARRAYSIZE(a) (sizeof(a) / sizeof((a)[0]))
#define FIELD_OFFSET(t, f) offsetof(t, f)
#define InterlockedIncrement64 InterlockedIncrement
#define GetCurrentThreadId() 42
typedef uint8_t UCHAR, BOOLEAN;
typedef uint16_t USHORT;
typedef int64_t LONG64;
typedef uint64_t REGHANDLE, ULONGLONG;
typedef unsigned EVENT_INFO_CLASS;
typedef void *PEVENT_FILTER_DESCRIPTOR;
typedef struct { ULONG a; USHORT b, c; UCHAR d[8]; } GUID;
typedef const GUID *LPCGUID;
typedef struct {
	USHORT id;
	UCHAR version, channel, level, opcode;
	USHORT task;
	ULONG64 keyword;
} EVENT_DESCRIPTOR;
typedef struct { const void *ptr; ULONG size, Reserved; } EVENT_DATA_DESCRIPTOR;
static void (*control)(LPCGUID, ULONG, UCHAR, ULONGLONG, ULONGLONG, PEVENT_FILTER_DESCRIPTOR, void *);
static uint64_t now;
static unsigned events, registered;
static UCHAR payload[128];
static ULONG bytes;

uint64_t GetTickCount64(void) { return now; }
static ULONG EventRegister(LPCGUID guid, typeof(control) callback, void *ctx, REGHANDLE *out)
{
	assert(guid->a == 0x1ffd689b && !ctx && !registered);
	control = callback;
	*out = ++registered;
	return 0;
}
static void EventUnregister(REGHANDLE h);
static ULONG EventSetInformation(REGHANDLE h, EVENT_INFO_CLASS cls, void *data, ULONG n)
{
	assert(h == 1 && cls == 2 && n == *(USHORT *)data);
	assert(!strcmp((char *)data + 2, "Guesthouse.Ruxnumd.Lens"));
	return 0;
}
static void EventDataDescCreate(EVENT_DATA_DESCRIPTOR *d, const void *ptr, ULONG size)
{
	*d = (EVENT_DATA_DESCRIPTOR){ptr, size, 0};
}
static void EventWriteTransfer(REGHANDLE h, const EVENT_DESCRIPTOR *e, LPCGUID a, LPCGUID b,
			       ULONG n, EVENT_DATA_DESCRIPTOR *d)
{
	static const char fault[] = "\0Fault\0version\0\004kind\0\004count\0\010detail\0\202\043";
	static const char frame[] = "\0FrameCommit\0version\0\004frame\0\012ctx\0\006queue\0\006open_serial\0\010"
		"commit_no\0\012present_tid\0\010present_qpc\0\012";
	static const char read[] = "\0FrameRead\0version\0\004producer_ctx\0\006producer_open_serial\0\010"
		"producer_queue\0\006producer_commit_no\0\012reader_ctx\0\006reader_open_serial\0\010"
		"reader_queue\0\006reader_commit_no\0\012";
	const char *schema = e->opcode == 10 ? fault : e->opcode == 11 ? frame : read;
	assert(h == registered && h && !a && !b && n == 3 && e->channel == 11 && e->level == 4);
	assert(d[0].Reserved == 2 && d[1].Reserved == 1 && !d[2].Reserved);
	assert(d[1].size == *(const USHORT *)d[1].ptr);
	assert(e->opcode >= 10 && e->opcode <= 12 && e->keyword == (e->opcode == 10 ? 1u : 2u));
	assert(d[1].size == (e->opcode == 10 ? sizeof(fault) : e->opcode == 11 ? sizeof(frame) : sizeof(read)) + 1);
	assert(!memcmp((const char *)d[1].ptr + 2, schema, d[1].size - 2));
	assert(d[2].size <= sizeof(payload));
	memcpy(payload, d[2].ptr, bytes = d[2].size);
	events++;
}

static BOOLEAN ending;
static BOOLEAN is_ending(void) { return ending; }
#undef AcquireSRWLockExclusive
#undef AcquireSRWLockShared
#define AcquireSRWLockExclusive(l) (assert(!ending), (void)pthread_rwlock_wrlock(l))
#define AcquireSRWLockShared(l) (assert(!ending), (void)pthread_rwlock_rdlock(l))
#include "../../ruxnwddm/umd_lens.c"

static void EventUnregister(REGHANDLE h)
{
	// A writer that passed its initial keyword check can still arrive.
	assert(h == registered--);
	assert(!__atomic_load_n(&registration, __ATOMIC_RELAXED));
	lens_read(5, 6, 0, 7, 4, 6, 8);
}

static void omitted(const char *text) { LENS_FAULT(LENS_LEFT_OUT, text); }

int main(void)
{
	struct lens_present present;
	char text[126];
	lens_register();
	omitted("off");
	assert(!events);
	control(NULL, 1, 3, 3, 0, NULL, NULL);
	assert(!lens_enabled(LENS_LIGHT | LENS_DEEP));
	control(NULL, 1, 4, 1, 0, NULL, NULL);
	assert(lens_enabled(LENS_LIGHT) && !lens_enabled(LENS_DEEP));
	omitted("copy");
	assert(events == 1 && bytes == 11 && !memcmp(payload, "\1\1\1\0\0\0copy", bytes));
	now = 999;
	for (unsigned i = 0; i < 9999; i++)
		omitted("different text");
	assert(events == 1);
	now++;
	omitted("last");
	assert(events == 2 && !memcmp(payload, "\1\1\020\047\0\0last", 11));
	memset(text, 'x', 119);
	strcpy(text + 119, "\xe2\x82\xac");
	LENS_FAULT(LENS_LEFT_OUT, text);
	assert(events == 3 && bytes == 126 && !payload[125]);
	lens_fault(LENS_LEFT_OUT, text, "one");
	lens_fault(LENS_STAND_IN, text, "two");
	assert(events == 5 && payload[1] == 2);
	control(NULL, 1, 4, 2, 0, NULL, NULL);
	omitted("deep alone");
	assert(events == 5);
	lens_begin(&present, 9);
	lens_writer(9, 5, 6, 8);
	lens_writer(9, 5, 6, 7);
	lens_writer(10, 4, 77, 99);
	lens_present(&present);
	assert(events == 6 && bytes == 37 && payload[0] == 1 && payload[1] == 1);
	assert(payload[9] == 5 && !payload[11] && payload[13] == 6 && payload[17] == 8);
	assert(payload[25] == 42 && !memcmp(&present.qpc, payload + 29, 8));
	control(NULL, 0, 0, 0, 0, NULL, NULL);
	control(NULL, 1, 0, 0, 0, NULL, NULL);
	omitted("new run");
	assert(events == 7 && payload[2] == 1);
	lens_present(&present);
	assert(events == 8 && payload[17] == 0);
	lens_read(5, 6, 0, 7, 5, 6, 8);
	lens_read(5, 0, 0, 7, 4, 6, 8);
	lens_read(5, 6, 0, 0, 4, 6, 8);
	lens_read(5, 6, 65536, 7, 4, 6, 8);
	assert(events == 8);
	lens_read(0x0201, 0x06050403, 0x0807, 0x100f0e0d0c0b0a09ULL,
		  0x1211, 0x16151413, 0x201f1e1d1c1b1a19ULL);
	assert(events == 9 && bytes == 33 && payload[0] == 1);
	for (unsigned i = 1; i < bytes; ++i)
		assert(payload[i] == ((i == 23 || i == 24) ? 0 : i));
	memset(text, 'A', 120);
	text[120] = (char)0x80;
	text[121] = 0;
	LENS_FAULT(LENS_CALL_FAILED, text);
	assert(events == 10 && bytes == 127 && payload[125] == 'A' && !payload[126]);
	// Fill the table of distinct sites. A later fault of each kind
	// still needs its own first report.
	static char sites[520];
	control(NULL, 0, 0, 0, 0, NULL, NULL);
	control(NULL, 1, 4, 1, 0, NULL, NULL);
	for (unsigned i = 0; i < 512; i++)
		lens_fault(LENS_DXMT_ERROR, &sites[i], "different sites");
	assert(events == 522);
	for (unsigned k = 1; k <= 7; ++k)
		lens_fault(k, &sites[512 + k], "overflow");
	assert(events == 529);
	strcpy(text, "overflow tail");
	lens_fault(LENS_DEVICE_LOST, &sites[519], text);
	lens_fault(LENS_DEVICE_LOST, &sites[519], text);
	strcpy(text, "unrelated");
	now += 999;
	lens_flush_faults(FALSE);
	assert(events == 529);
	++now;
	lens_flush_faults(FALSE);
	assert(events == 530 && payload[1] == LENS_DEVICE_LOST && payload[2] == 2);
	assert(!strcmp((char *)payload + 6, "overflow tail"));
	lens_flush_faults(FALSE);
	assert(events == 530 && !due_ms);

	control(NULL, 0, 0, 0, 0, NULL, NULL);
	control(NULL, 1, 4, 1, 0, NULL, NULL);
	omitted("first");
	omitted("second");
	omitted("third");
	// Another Present is between slots in its scan. The zero deadline
	// is only a hint, even when the last device or the DLL goes away.
	__atomic_store_n(&due_ms, 0, __ATOMIC_RELAXED);
	lens_flush_faults(TRUE);
	assert(events == 532 && payload[2] == 2 && !due_ms);
	omitted("on unload");
	__atomic_store_n(&due_ms, 0, __ATOMIC_RELAXED);
	lens_unregister(FALSE);
	assert(events == 533 && payload[2] == 1 && !due_ms);
	assert(!registered && !lens_keywords);
	lens_register();
	control(NULL, 1, 4, 3, 0, NULL, NULL);
	// Both presents use the same surface. Flush1 can bind before or
	// after the encoder publishes its signal. Delay the CPU wake until
	// the next frame has overwritten that surface.
	struct lens_present first, second;
	HANDLE ev1 = &first, ev2 = &second;
	lens_begin(&first, 17);
	lens_arm(ev1, &first);
	lens_sync(ev1, 23, 100);
	lens_writer(17, 7, 3, 10);
	lens_sync(NULL, 23, 100);
	lens_begin(&second, 17);
	lens_arm(ev2, &second);
	lens_writer(17, 7, 3, 11);
	lens_sync(NULL, 23, 101);
	assert(events == 534 && payload[1] == first.frame && payload[17] == 10);
	lens_sync(ev2, 23, 101);
	assert(events == 535 && payload[1] == second.frame && payload[17] == 11);
	lens_sync(NULL, 23, 0); // event id was reused
	lens_arm(ev1, &first);
	lens_sync(ev1, 23, 101);
	assert(events == 535);
	lens_writer(17, 7, 3, 12);
	lens_sync(NULL, 23, 101);
	assert(events == 536 && payload[17] == 12);
	// The UMD can close a handle while the two providers disagree
	// about which keywords are enabled.
	lens_arm(ev1, &first);
	__atomic_store_n(&lens_keywords, 0, __ATOMIC_RELAXED);
	lens_arm(ev1, NULL);
	__atomic_store_n(&lens_keywords, 3, __ATOMIC_RELAXED);
	lens_sync(ev1, 23, 101);
	assert(events == 536);
	// Another event with the same low bits must not replace this one.
	lens_arm(ev1, &first);
	lens_sync(NULL, 23 + 128, 0);
	lens_sync(NULL, 23 + 128, 105);
	lens_sync(ev1, 23, 101);
	assert(events == 537 && payload[17] == 12);
	// A later chunk has signalled without changing the image.
	lens_arm(ev1, &first);
	lens_writer(17, 7, 3, 13);
	lens_sync(NULL, 23, 102);
	lens_sync(NULL, 23, 103);
	lens_sync(ev1, 23, 102);
	assert(events == 538 && payload[17] == 13);
	// Values can skip the exact target. The first crossing is enough.
	lens_arm(ev1, &first);
	lens_sync(ev1, 23, 104);
	lens_writer(17, 7, 3, 14);
	lens_sync(NULL, 23, 105);
	assert(events == 539 && payload[17] == 14);
	// But a writer after that crossing is never evidence for this frame.
	lens_arm(ev1, &first);
	lens_writer(17, 7, 3, 15);
	lens_sync(NULL, 23, 106);
	lens_writer(17, 7, 3, 16);
	lens_sync(NULL, 23, 107);
	lens_sync(ev1, 23, 106);
	lens_sync(NULL, 23, 108);
	assert(events == 539);
	for (unsigned i = 0; i < ARRAYSIZE(pending_frames); ++i)
		assert(pending_frames[i].handle != ev1);
	omitted("ending");
	assert(due_ms);
	// Another DLL can tear down a device during ExitProcess before
	// this DLL's process detach. No owner remains to release its locks.
	shutting_down = is_ending;
	ending = TRUE;
	lens_writer(17, 7, 3, 13);
	lens_present(&first);
	lens_arm(ev1, NULL);
	lens_sync(NULL, 23, 102);
	control(NULL, 0, 0, 0, 0, NULL, NULL);
	lens_unregister(TRUE);
	assert(registered && !lens_keywords);
	omitted("process exit");
	assert(events == 539);
	puts("Lens: schemas, keywords, fault rates, UTF-8, per-surface commits and reads passed");
}
